// Modified for parasol: all notifications share one connection to the session
// bus instead of taking two threads each, and can be dismissed (PAR-66).

//! System notifications over the XDG notifications D-Bus interface.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::pin::pin;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

use futures::StreamExt as _;
use futures::channel::mpsc;
use futures::future::{self, Either};
use gpui::{
    BackgroundExecutor, ForegroundExecutor, SharedString, SystemNotification,
    SystemNotificationResponse, Task,
};
use gpui_util::collections::FxHashMap;
use zbus::{Connection, MatchRule, Message, MessageStream, Variant, names::OwnedUniqueName};

// https://specifications.freedesktop.org/notification/latest/protocol.html
const SERVICE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

/// The XDG action key invoked when the user activates the notification body
/// rather than a specific action button.
const DEFAULT_ACTION: &str = "default";

/// How long a service that does not answer may hold up the end of the application.
const FINISH_TIMEOUT: Duration = Duration::from_millis(500);

type ResponseCallback = Rc<RefCell<Option<Box<dyn FnMut(SystemNotificationResponse)>>>>;

enum Request {
    Show {
        app_name: String,
        notification: SystemNotification,
    },
    Dismiss {
        tag: String,
    },
}

pub(crate) struct SystemNotificationState {
    /// To the task that talks to the notification service, which the first notification starts.
    requests: Option<mpsc::UnboundedSender<Request>>,
    /// Disconnects as that task ends.
    served: Option<Receiver<()>>,
    response_sender: mpsc::UnboundedSender<SystemNotificationResponse>,
    response_receiver: Option<mpsc::UnboundedReceiver<SystemNotificationResponse>>,
    callback: ResponseCallback,
    _response_task: Option<Task<()>>,
}

impl SystemNotificationState {
    pub(crate) fn new() -> Self {
        let (response_sender, response_receiver) = mpsc::unbounded();
        Self {
            requests: None,
            served: None,
            response_sender,
            response_receiver: Some(response_receiver),
            callback: Rc::new(RefCell::new(None)),
            _response_task: None,
        }
    }

    pub(crate) fn show(
        &mut self,
        executor: &BackgroundExecutor,
        app_name: Option<&str>,
        notification: SystemNotification,
    ) {
        let requests = self.requests.get_or_insert_with(|| {
            let (sender, receiver) = mpsc::unbounded();
            let (serving, served) = channel();
            self.served = Some(served);
            let responses = self.response_sender.clone();
            executor
                .spawn(async move {
                    serve(receiver, responses, Connection::session).await;
                    drop(serving);
                })
                .detach();
            sender
        });
        let app_name = app_name.map_or_else(executable_name, str::to_owned);
        requests
            .unbounded_send(Request::Show {
                app_name,
                notification,
            })
            .ok();
    }

    pub(crate) fn dismiss(&self, tag: &str) {
        if let Some(requests) = &self.requests {
            requests
                .unbounded_send(Request::Dismiss {
                    tag: tag.to_owned(),
                })
                .ok();
        }
    }

    /// Waits until the service was asked for everything. Called before the process exits, which
    /// would otherwise leave notifications there that were dismissed last.
    pub(crate) fn finish(&mut self) {
        self.requests = None;
        if let Some(served) = self.served.take()
            && served.recv_timeout(FINISH_TIMEOUT) == Err(RecvTimeoutError::Timeout)
        {
            log::warn!("the notification service does not answer");
        }
    }

    pub(crate) fn on_response(
        &mut self,
        executor: &ForegroundExecutor,
        callback: Box<dyn FnMut(SystemNotificationResponse)>,
    ) {
        *self.callback.borrow_mut() = Some(callback);

        // Responses arrive in the background; this task hands them to the
        // registered callback on the main thread.
        if let Some(mut receiver) = self.response_receiver.take() {
            let callback = self.callback.clone();
            self._response_task = Some(executor.spawn(async move {
                while let Some(response) = receiver.next().await {
                    // Take the callback out for the call: it may re-enter the
                    // platform or replace itself.
                    let taken = callback.borrow_mut().take();
                    if let Some(mut taken) = taken {
                        taken(response);
                        callback.borrow_mut().get_or_insert(taken);
                    }
                }
            }));
        }
    }
}

fn executable_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|path| Some(path.file_name()?.to_string_lossy().into_owned()))
        .unwrap_or_default()
}

/// Shows and dismisses notifications until the application drops its end, and
/// tells it which ones the user activates.
async fn serve<C: Future<Output = zbus::Result<Connection>>>(
    mut requests: mpsc::UnboundedReceiver<Request>,
    responses: mpsc::UnboundedSender<SystemNotificationResponse>,
    connect: impl Fn() -> C,
) {
    while let Some(request) = requests.next().await {
        // Without a connection there is nothing to dismiss.
        if !matches!(request, Request::Show { .. }) {
            continue;
        }
        let mut service = match Service::new(&connect, &responses).await {
            Ok(service) => service,
            Err(error) => {
                log::warn!("failed to show system notification: {error}");
                continue;
            }
        };
        service.handle(request).await;
        // After a connection that ended, the next notification makes another one.
        loop {
            match future::select(requests.next(), service.signals.next()).await {
                Either::Left((Some(request), _)) => service.handle(request).await,
                Either::Left((None, _)) => return,
                Either::Right((Some(Ok(signal)), _)) => service.hear(&signal),
                Either::Right((Some(Err(error)), _)) => {
                    log::warn!("lost the connection to the notification service: {error}");
                    break;
                }
                Either::Right((None, _)) => break,
            }
        }
    }
}

struct Shown {
    tag: SharedString,
    action_ids: FxHashMap<String, SharedString>,
}

struct Service {
    connection: Connection,
    signals: MessageStream,
    /// Signals that came while the service was asked for something.
    unheard: VecDeque<Message>,
    /// The process that gave `shown` its ids. Another one counts anew, and gives
    /// the same ids to the notifications of other applications.
    process: Option<OwnedUniqueName>,
    shown: FxHashMap<u32, Shown>,
    responses: mpsc::UnboundedSender<SystemNotificationResponse>,
}

impl Service {
    async fn new<C: Future<Output = zbus::Result<Connection>>>(
        connect: impl Fn() -> C,
        responses: &mpsc::UnboundedSender<SystemNotificationResponse>,
    ) -> zbus::Result<Self> {
        let connection = connect().await?;
        let rule = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(SERVICE)
            .path(PATH)
            .interface(SERVICE)
            .build()?;
        let signals = MessageStream::for_match_rule(rule, &connection, None).await?;
        Ok(Self {
            connection,
            signals,
            unheard: VecDeque::new(),
            process: None,
            shown: FxHashMap::default(),
            responses: responses.clone(),
        })
    }

    async fn handle(&mut self, request: Request) {
        match request {
            Request::Show {
                app_name,
                notification,
            } => {
                if let Err(error) = self.show(&app_name, notification).await {
                    log::warn!("failed to show system notification: {error}");
                }
            }
            Request::Dismiss { tag } => self.dismiss(&tag).await,
        }
        while let Some(signal) = self.unheard.pop_front() {
            self.hear(&signal);
        }
    }

    async fn show(&mut self, app_name: &str, notification: SystemNotification) -> zbus::Result<()> {
        let mut actions = vec![DEFAULT_ACTION.to_owned(), DEFAULT_ACTION.to_owned()];
        let mut action_ids = FxHashMap::default();
        for (index, action) in notification.actions.iter().enumerate() {
            let transport_id = format!("gpui-action-{index}");
            actions.extend([transport_id.clone(), action.label.to_string()]);
            action_ids.insert(transport_id, action.id.clone());
        }
        let replaces_id = 0u32;
        let icon = "";
        let hints = FxHashMap::<&str, Variant<'_>>::default();
        let expire_timeout = -1i32;
        let arguments = (
            app_name,
            replaces_id,
            icon,
            notification.title.as_ref(),
            notification.body.as_ref(),
            actions,
            hints,
            expire_timeout,
        );
        let connection = self.connection.clone();
        let call = connection.call_method(Some(SERVICE), PATH, Some(SERVICE), "Notify", &arguments);
        let reply = self.answer(call).await?;
        let id = reply.body().deserialize::<u32>()?;
        let process = reply.header().sender().map(|name| name.to_owned().into());
        if self.process != process {
            self.shown.clear();
            self.process = process;
        }
        self.shown.insert(
            id,
            Shown {
                tag: notification.tag,
                action_ids,
            },
        );
        Ok(())
    }

    /// Closes every notification with the tag.
    async fn dismiss(&mut self, tag: &str) {
        let ids: Vec<u32> = self
            .shown
            .iter()
            .filter(|(_, shown)| shown.tag == tag)
            .map(|(id, _)| *id)
            .collect();
        let connection = self.connection.clone();
        for id in ids {
            self.shown.remove(&id);
            let arguments = (id,);
            let call = connection.call_method(
                Some(SERVICE),
                PATH,
                Some(SERVICE),
                "CloseNotification",
                &arguments,
            );
            // The service may have closed it meanwhile, which some answer with an error.
            if let Err(error) = self.answer(call).await {
                log::debug!("failed to dismiss system notification: {error}");
            }
        }
    }

    /// Waits for the answer to a call, and keeps the signals that come before it.
    async fn answer(
        &mut self,
        call: impl Future<Output = zbus::Result<Message>>,
    ) -> zbus::Result<Message> {
        let mut reply = pin!(call);
        // The connection stops reading once the queue of a stream is full, and the answer
        // comes behind the signals that fill it.
        loop {
            match future::select(reply.as_mut(), self.signals.next()).await {
                Either::Left((reply, _)) => return reply,
                Either::Right((Some(Ok(signal)), _)) => self.unheard.push_back(signal),
                Either::Right((Some(Err(_)) | None, _)) => return reply.await,
            }
        }
    }

    fn hear(&mut self, signal: &Message) {
        let header = signal.header();
        // Signals are for all applications, and each has to look for its own ids.
        if self.process.as_ref().map(|process| process.as_str())
            != header.sender().map(|sender| sender.as_str())
        {
            return;
        }
        match header.member().map(|member| member.as_str()) {
            Some("ActionInvoked") => {
                let Ok((id, transport_id)) = signal.body().deserialize::<(u32, String)>() else {
                    return;
                };
                let Some(shown) = self.shown.get(&id) else {
                    return;
                };
                let Some(action_id) = response_action_id(&transport_id, &shown.action_ids) else {
                    log::warn!("system notification returned unknown action {transport_id:?}");
                    return;
                };
                self.responses
                    .unbounded_send(SystemNotificationResponse {
                        tag: shown.tag.clone(),
                        action_id,
                    })
                    .ok();
            }
            Some("NotificationClosed") => {
                if let Ok((id, _reason)) = signal.body().deserialize::<(u32, u32)>() {
                    self.shown.remove(&id);
                }
            }
            _ => {}
        }
    }
}

fn response_action_id(
    transport_id: &str,
    action_ids: &FxHashMap<String, SharedString>,
) -> Option<Option<SharedString>> {
    if transport_id == DEFAULT_ACTION {
        Some(None)
    } else {
        action_ids.get(transport_id).cloned().map(Some)
    }
}

#[cfg(test)]
#[path = "system_notifications_tests.rs"]
mod tests;
