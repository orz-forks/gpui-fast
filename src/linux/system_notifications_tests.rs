// Written for parasol (PAR-66), but for the first test.

use super::*;
use crate::linux::power::tests::TestBus;
use futures::channel::oneshot;
use gpui::SystemNotificationAction;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use zbus::{OwnedVariant, message::Header};

#[test]
fn caller_action_ids_do_not_collide_with_transport_action_ids() {
    let action_ids = FxHashMap::from_iter([
        ("gpui-action-0".to_string(), SharedString::from("default")),
        ("gpui-action-1".to_string(), SharedString::from("__closed")),
    ]);

    assert_eq!(response_action_id(DEFAULT_ACTION, &action_ids), Some(None));
    assert_eq!(
        response_action_id("gpui-action-0", &action_ids),
        Some(Some("default".into()))
    );
    assert_eq!(
        response_action_id("gpui-action-1", &action_ids),
        Some(Some("__closed".into()))
    );
    assert_eq!(response_action_id("unknown", &action_ids), None);
}

/// What the service was asked for.
#[derive(Debug, PartialEq)]
enum Asked {
    Notify {
        id: u32,
        sender: String,
        app_name: String,
        summary: String,
        actions: Vec<String>,
    },
    Close(u32),
}

struct Notifications {
    last_id: AtomicU32,
    asked: mpsc::UnboundedSender<Asked>,
}

/// More than zbus keeps for one stream.
const MANY: u32 = 200;
/// The title of a notification whose answer comes behind many signals, the click on it last.
const BUSY: &str = "busy";

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Notifications {
    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        app_name: String,
        _replaces_id: u32,
        _app_icon: String,
        summary: String,
        _body: String,
        actions: Vec<String>,
        _hints: HashMap<String, OwnedVariant>,
        _expire_timeout: i32,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> u32 {
        let id = self.last_id.fetch_add(1, Ordering::Relaxed) + 1;
        if summary == BUSY {
            for other in 0..MANY {
                close(connection, 1000 + other, 1).await;
            }
            click(connection, id, DEFAULT_ACTION).await;
        }
        self.asked
            .unbounded_send(Asked::Notify {
                id,
                sender: header.sender().unwrap().to_string(),
                app_name,
                summary,
                actions,
            })
            .unwrap();
        id
    }

    async fn close_notification(&self, id: u32, #[zbus(connection)] connection: &Connection) {
        self.asked.unbounded_send(Asked::Close(id)).unwrap();
        close(connection, id, 3).await;
    }
}

async fn close(connection: &Connection, id: u32, reason: u32) {
    connection
        .emit_signal(
            None::<&str>,
            PATH,
            SERVICE,
            "NotificationClosed",
            &(id, reason),
        )
        .await
        .unwrap();
}

async fn click(connection: &Connection, id: u32, action: &str) {
    connection
        .emit_signal(None::<&str>, PATH, SERVICE, "ActionInvoked", &(id, action))
        .await
        .unwrap();
}

/// The application and the service, on a bus of their own.
struct Desktop {
    _bus: TestBus,
    address: String,
    service: Connection,
    asked: mpsc::UnboundedReceiver<Asked>,
    requests: mpsc::UnboundedSender<Request>,
    responses: mpsc::UnboundedReceiver<SystemNotificationResponse>,
    ended: oneshot::Receiver<()>,
}

async fn start_service(
    address: &str,
    last_id: u32,
) -> (Connection, mpsc::UnboundedReceiver<Asked>) {
    let (sender, asked) = mpsc::unbounded();
    let notifications = Notifications {
        last_id: AtomicU32::new(last_id),
        asked: sender,
    };
    let service = zbus::connection::Builder::address(address)
        .serve_at(PATH, notifications)
        .name(SERVICE)
        .build()
        .await
        .unwrap();
    (service, asked)
}

impl Desktop {
    async fn show(&mut self, tag: &str, title: &str) -> u32 {
        self.show_with(tag, title, Vec::new()).await.0
    }

    async fn show_with(
        &mut self,
        tag: &str,
        title: &str,
        actions: Vec<SystemNotificationAction>,
    ) -> (u32, String) {
        let notification = SystemNotification {
            tag: tag.to_owned().into(),
            title: title.to_owned().into(),
            body: "body".into(),
            actions,
        };
        self.requests
            .unbounded_send(Request::Show {
                app_name: "parasol".to_owned(),
                notification,
            })
            .unwrap();
        match self.asked.next().await.unwrap() {
            Asked::Notify {
                id,
                sender,
                app_name,
                summary,
                ..
            } => {
                assert_eq!((app_name.as_str(), summary.as_str()), ("parasol", title));
                (id, sender)
            }
            other => panic!("{other:?}"),
        }
    }

    fn dismiss(&self, tag: &str) {
        self.requests
            .unbounded_send(Request::Dismiss {
                tag: tag.to_owned(),
            })
            .unwrap();
    }

    async fn activated(&mut self) -> (String, Option<SharedString>) {
        let response = self.responses.next().await.unwrap();
        (response.tag.to_string(), response.action_id)
    }
}

/// Runs the steps beside the task under test.
#[expect(
    clippy::disallowed_methods,
    reason = "real D-Bus I/O requires a wall-clock timeout, not a GPUI scheduler timer"
)]
fn with_desktop(steps: impl AsyncFnOnce(&mut Desktop)) {
    async_io::block_on(async {
        let (bus, address) = TestBus::start().unwrap();
        let (service, asked) = start_service(&address, 0).await;
        let (requests, request_receiver) = mpsc::unbounded();
        let (response_sender, responses) = mpsc::unbounded();
        let (ending, ended) = oneshot::channel();
        let bus_address = address.clone();
        let task = async move {
            serve(request_receiver, response_sender, || async {
                zbus::connection::Builder::address(bus_address.as_str())
                    .build()
                    .await
            })
            .await;
            ending.send(()).ok();
            future::pending::<std::convert::Infallible>().await
        };
        let mut desktop = Desktop {
            _bus: bus,
            address,
            service,
            asked,
            requests,
            responses,
            ended,
        };
        let (task, steps) = (pin!(task), pin!(steps(&mut desktop)));
        let steps = future::select(task, steps);
        let timeout = async_io::Timer::after(Duration::from_secs(15));
        match future::select(steps, timeout).await {
            Either::Left((Either::Right(_), _)) => {}
            Either::Left((Either::Left((never, _)), _)) => match never {},
            Either::Right(_) => panic!("timed out"),
        }
    });
}

#[test]
fn notifications_share_a_connection_and_answer_with_their_own_tag() {
    with_desktop(async |desktop| {
        let mut senders = Vec::new();
        for number in 0..50 {
            let (id, sender) = desktop
                .show_with(&format!("tag {number}"), "title", Vec::new())
                .await;
            assert_eq!(id, number + 1);
            senders.push(sender);
        }
        senders.dedup();
        assert_eq!(senders.len(), 1);

        click(&desktop.service, 8, DEFAULT_ACTION).await;
        assert_eq!(desktop.activated().await, ("tag 7".to_owned(), None));

        let actions = ["yes", "no"].map(|id| SystemNotificationAction {
            id: id.into(),
            label: format!("Say {id}").into(),
        });
        let (id, _) = desktop.show_with("asks", "title", actions.into()).await;
        click(&desktop.service, id, "gpui-action-1").await;
        assert_eq!(
            desktop.activated().await,
            ("asks".to_owned(), Some("no".into()))
        );
    });
}

#[test]
fn dismissing_closes_every_notification_with_the_tag() {
    with_desktop(async |desktop| {
        // Before anything was shown.
        desktop.dismiss("a");
        let first = desktop.show("a", "one").await;
        let other = desktop.show("b", "two").await;
        let second = desktop.show("a", "three").await;
        desktop.dismiss("a");
        let mut closed = Vec::new();
        for _ in 0..2 {
            match desktop.asked.next().await.unwrap() {
                Asked::Close(id) => closed.push(id),
                other => panic!("{other:?}"),
            }
        }
        closed.sort();
        assert_eq!(closed, [first, second]);

        click(&desktop.service, first, DEFAULT_ACTION).await;
        click(&desktop.service, other, DEFAULT_ACTION).await;
        assert_eq!(desktop.activated().await, ("b".to_owned(), None));
    });
}

#[test]
fn a_closed_notification_is_forgotten() {
    with_desktop(async |desktop| {
        let closed = desktop.show("closed", "one").await;
        let open = desktop.show("open", "two").await;
        close(&desktop.service, closed, 2).await;
        click(&desktop.service, closed, DEFAULT_ACTION).await;
        click(&desktop.service, open, DEFAULT_ACTION).await;
        assert_eq!(desktop.activated().await, ("open".to_owned(), None));

        // Nor is it closed again.
        desktop.dismiss("closed");
        desktop.show("next", "three").await;
    });
}

/// The desktop's shell was started again, and its numbers begin at one.
#[test]
fn ids_of_another_service_are_not_taken_for_those_of_the_last() {
    with_desktop(async |desktop| {
        assert_eq!(desktop.show("old", "one").await, 1);
        desktop.service.release_name(SERVICE).await.unwrap();
        let (service, asked) = start_service(&desktop.address, 1).await;
        desktop.asked = asked;
        // The first one is of another application now.
        click(&service, 1, DEFAULT_ACTION).await;
        assert_eq!(desktop.show("new", "two").await, 2);
        click(&service, 1, DEFAULT_ACTION).await;
        click(&service, 2, DEFAULT_ACTION).await;
        assert_eq!(desktop.activated().await, ("new".to_owned(), None));
    });
}

#[test]
fn an_answer_behind_many_signals_arrives() {
    with_desktop(async |desktop| {
        desktop.show("busy", BUSY).await;
        assert_eq!(desktop.activated().await, ("busy".to_owned(), None));
        let next = desktop.show("next", "title").await;
        click(&desktop.service, next, DEFAULT_ACTION).await;
        assert_eq!(desktop.activated().await, ("next".to_owned(), None));
    });
}

#[test]
fn what_was_dismissed_last_is_closed_before_the_end() {
    with_desktop(async |desktop| {
        for title in ["one", "two", "three"] {
            desktop.show("a", title).await;
        }
        desktop.dismiss("a");
        desktop.requests.close_channel();
        (&mut desktop.ended).await.unwrap();
        let mut closed = Vec::new();
        while let Ok(Asked::Close(id)) = desktop.asked.try_recv() {
            closed.push(id);
        }
        closed.sort();
        assert_eq!(closed, [1, 2, 3]);
    });
}
