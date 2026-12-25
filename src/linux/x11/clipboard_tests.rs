// Written for parasol (PAR-73, PAR-105).

//! Pastes from the clipboard thread, over a real X server.
//!
//! They take the clipboard of the X server in `DISPLAY`, so give them one of
//! their own, such as `Xwayland :9 -noreset`, and run them with `--ignored`.
//! Without `-noreset` it refuses connections as the last client leaves.

use super::*;
use x11rb::protocol::xproto::Window;

/// More than any X server takes in one request, and not a multiple of a part.
const LARGE: usize = 21 * 1024 * 1024 + 7;
const DEADLINE: Duration = Duration::from_secs(10);

/// The tests share the selections of one X server.
static ONE_AT_A_TIME: Mutex<()> = parking_lot::const_mutex(());

fn display() -> String {
    std::env::var("DISPLAY").expect("DISPLAY names no X server to test the clipboard with")
}

fn pattern(len: usize, seed: usize) -> Vec<u8> {
    let cycle: Vec<u8> = (0..251).map(|i| ((i + seed) % 251) as u8).collect();
    let mut bytes = cycle.repeat(len / cycle.len() + 1);
    bytes.truncate(len);
    bytes
}

/// A clipboard with a thread of its own, beside the one of the process.
struct Owner {
    inner: Arc<Inner>,
    thread: Option<JoinHandle<()>>,
}

impl Owner {
    fn new() -> Self {
        let inner = Arc::new(Inner::new(&display()).unwrap());
        let thread = std::thread::spawn({
            let inner = Arc::clone(&inner);
            move || serve_requests(inner).unwrap()
        });
        Self {
            inner,
            thread: Some(thread),
        }
    }

    fn copy(&self, bytes: Vec<u8>, format: Atom, selection: ClipboardKind) {
        let data = vec![ClipboardData {
            bytes: bytes.into(),
            format,
        }];
        self.inner.write(data, selection, WaitConfig::None).unwrap();
        self.inner.server.conn.sync().unwrap();
    }

    fn serves(&self) -> bool {
        !self.inner.serve_stopped.load(Ordering::Relaxed)
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        let server = &self.inner.server;
        server.conn.destroy_window(server.win_id).unwrap();
        server.conn.flush().unwrap();
        let ended = self.thread.take().unwrap().join();
        if !std::thread::panicking() {
            ended.unwrap();
        }
    }
}

/// A program that pastes, one step at a time.
struct Program {
    x: XContext,
    atoms: Atoms,
}

impl Program {
    fn new() -> Self {
        let x = XContext::new(&display()).unwrap();
        let atoms = Atoms::new(&x.conn).unwrap().reply().unwrap();
        Self { x, atoms }
    }

    fn event<T>(&self, mut wanted: impl FnMut(&Event) -> Option<T>) -> T {
        let deadline = Instant::now() + DEADLINE;
        while Instant::now() < deadline {
            match self.x.conn.poll_for_event().unwrap() {
                Some(event) => {
                    if let Some(found) = wanted(&event) {
                        return found;
                    }
                }
                None => std::thread::sleep(Duration::from_millis(1)),
            }
        }
        panic!("the clipboard gave no answer");
    }

    fn take_property(&self) -> (Atom, Vec<u8>) {
        let reply = self
            .x
            .conn
            .get_property(
                true,
                self.x.win_id,
                self.atoms.ARBOARD_CLIPBOARD,
                AtomEnum::ANY,
                0,
                u32::MAX / 4,
            )
            .unwrap()
            .reply()
            .unwrap();
        (reply.type_, reply.value)
    }

    /// Asks for the selection and reads the first answer to it.
    fn ask(&self, selection: Atom, target: Atom) -> (Atom, Vec<u8>) {
        self.try_ask(selection, target)
            .expect("the clipboard refused the paste")
    }

    /// Gives `None` if the clipboard refuses.
    fn try_ask(&self, selection: Atom, target: Atom) -> Option<(Atom, Vec<u8>)> {
        self.x
            .conn
            .convert_selection(
                self.x.win_id,
                selection,
                target,
                self.atoms.ARBOARD_CLIPBOARD,
                Time::CURRENT_TIME,
            )
            .unwrap();
        self.x.conn.flush().unwrap();
        let property = self.event(|event| match event {
            Event::SelectionNotify(event) => Some(event.property),
            _ => None,
        });
        (property != NONE).then(|| self.take_property())
    }

    /// The name, the type and the content of everything on offer besides the list itself.
    fn all_on_offer(&self, selection: Atom) -> Vec<(String, Option<(String, Vec<u8>)>)> {
        let name = |atom| {
            let reply = self.x.conn.get_atom_name(atom).unwrap().reply().unwrap();
            String::from_utf8(reply.name).unwrap()
        };
        let (type_, list) = self.ask(selection, self.atoms.TARGETS);
        assert_eq!(type_, u32::from(AtomEnum::ATOM));
        list.chunks_exact(4)
            .map(|atom| Atom::from_ne_bytes(atom.try_into().unwrap()))
            .filter(|target| *target != self.atoms.TARGETS)
            .map(|target| {
                let given = self.try_ask(selection, target);
                (
                    name(target),
                    given.map(|(type_, bytes)| (name(type_), bytes)),
                )
            })
            .collect()
    }

    /// Asks for what is too large for one request.
    fn begin(&self, selection: Atom, target: Atom, len: usize) {
        let (type_, size) = self.ask(selection, target);
        assert_eq!(type_, self.atoms.INCR);
        assert_eq!(size, (len as u32).to_ne_bytes());
    }

    /// The next part, which is empty after the last one.
    fn part(&self, target: Atom) -> Vec<u8> {
        self.event(|event| match event {
            Event::PropertyNotify(event)
                if event.atom == self.atoms.ARBOARD_CLIPBOARD
                    && event.state == Property::NEW_VALUE =>
            {
                Some(())
            }
            _ => None,
        });
        let (type_, bytes) = self.take_property();
        assert_eq!(type_, target);
        bytes
    }

    fn rest(&self, target: Atom) -> Vec<u8> {
        let mut all = Vec::new();
        loop {
            let part = self.part(target);
            if part.is_empty() {
                return all;
            }
            all.extend(part);
        }
    }

    /// Answers the request to save the clipboard before asking for anything, as KDE's manager does.
    fn answer_early(&self) {
        let request = self.event(|event| match event {
            Event::SelectionRequest(event) => Some(*event),
            _ => None,
        });
        let answer = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: request.sequence,
            time: request.time,
            requestor: request.requestor,
            selection: request.selection,
            target: request.target,
            property: NONE,
        };
        self.x
            .conn
            .send_event(false, request.requestor, EventMask::NO_EVENT, answer)
            .unwrap();
        self.x.conn.flush().unwrap();
    }

    fn own(&self, selection: Atom) -> Window {
        self.x
            .conn
            .set_selection_owner(self.x.win_id, selection, Time::CURRENT_TIME)
            .unwrap();
        self.x.conn.sync().unwrap();
        self.x.win_id
    }
}

#[test]
#[ignore = "needs an X server of its own in DISPLAY"]
fn what_is_too_large_for_a_request_arrives_whole() {
    let _guard = ONE_AT_A_TIME.lock();
    let owner = Owner::new();
    let atoms = owner.inner.atoms;
    for format in [atoms.PNG__MIME, atoms.UTF8_STRING] {
        let bytes = pattern(LARGE, 0);
        owner.copy(bytes.clone(), format, ClipboardKind::Secondary);
        let program = Program::new();
        for _ in 0..2 {
            program.begin(atoms.SECONDARY, format, LARGE);
            assert!(program.rest(format) == bytes);
        }
    }
}

#[test]
#[ignore = "needs an X server of its own in DISPLAY"]
fn what_fits_a_request_is_not_split() {
    let _guard = ONE_AT_A_TIME.lock();
    let owner = Owner::new();
    let atoms = owner.inner.atoms;
    let bytes = pattern(6 * 1024 * 1024, 0);
    owner.copy(bytes.clone(), atoms.PNG__MIME, ClipboardKind::Secondary);
    let (type_, pasted) = Program::new().ask(atoms.SECONDARY, atoms.PNG__MIME);
    assert_eq!(type_, atoms.PNG__MIME);
    assert!(pasted == bytes);
}

#[test]
#[ignore = "needs an X server of its own in DISPLAY"]
fn programs_that_paste_at_once_each_get_all_of_it() {
    let _guard = ONE_AT_A_TIME.lock();
    let owner = Owner::new();
    let atoms = owner.inner.atoms;
    let format = atoms.PNG__MIME;
    let bytes = pattern(LARGE, 0);
    owner.copy(bytes.clone(), format, ClipboardKind::Secondary);

    let (slow, fast) = (Program::new(), Program::new());
    slow.begin(atoms.SECONDARY, format, LARGE);
    let mut slowly = slow.part(format);
    fast.begin(atoms.SECONDARY, format, LARGE);
    slowly.extend(slow.part(format));
    assert!(fast.rest(format) == bytes);
    slowly.extend(slow.rest(format));
    assert!(slowly == bytes);
}

#[test]
#[ignore = "needs an X server of its own in DISPLAY"]
fn a_program_that_ends_as_it_pastes_leaves_the_clipboard_to_the_others() {
    let _guard = ONE_AT_A_TIME.lock();
    let owner = Owner::new();
    let atoms = owner.inner.atoms;
    let format = atoms.PNG__MIME;
    let bytes = pattern(LARGE, 0);
    owner.copy(bytes.clone(), format, ClipboardKind::Secondary);

    let (ends, stays) = (Program::new(), Program::new());
    ends.begin(atoms.SECONDARY, format, LARGE);
    ends.part(format);
    stays.begin(atoms.SECONDARY, format, LARGE);
    drop(ends);
    assert!(stays.rest(format) == bytes);
    assert!(owner.serves());

    // Nothing holds on to the picture for the program that is gone.
    let picture = Arc::downgrade(&owner.inner.secondary.data.read().as_ref().unwrap()[0].bytes);
    owner.copy(
        b"text".to_vec(),
        atoms.UTF8_STRING,
        ClipboardKind::Secondary,
    );
    let (_, text) = stays.ask(atoms.SECONDARY, atoms.UTF8_STRING);
    assert_eq!(text, b"text");
    assert_eq!(picture.strong_count(), 0);
}

#[test]
#[ignore = "needs an X server of its own in DISPLAY"]
fn a_paste_is_of_what_was_copied_as_it_began() {
    let _guard = ONE_AT_A_TIME.lock();
    let owner = Owner::new();
    let atoms = owner.inner.atoms;
    let format = atoms.PNG__MIME;
    let (first, second) = (pattern(LARGE, 0), pattern(LARGE, 100));
    owner.copy(first.clone(), format, ClipboardKind::Secondary);
    let (early, late) = (Program::new(), Program::new());
    early.begin(atoms.SECONDARY, format, LARGE);
    let mut pasted = early.part(format);
    owner.copy(second.clone(), format, ClipboardKind::Secondary);
    late.begin(atoms.SECONDARY, format, LARGE);
    pasted.extend(early.rest(format));
    assert!(pasted == first);
    assert!(late.rest(format) == second);
}

/// A program that gave up and pastes again takes the same property.
#[test]
#[ignore = "needs an X server of its own in DISPLAY"]
fn a_paste_can_begin_again() {
    let _guard = ONE_AT_A_TIME.lock();
    let owner = Owner::new();
    let atoms = owner.inner.atoms;
    let format = atoms.PNG__MIME;
    let bytes = pattern(LARGE, 0);
    owner.copy(bytes.clone(), format, ClipboardKind::Secondary);
    let program = Program::new();
    program.begin(atoms.SECONDARY, format, LARGE);
    program.part(format);
    program.begin(atoms.SECONDARY, format, LARGE);
    assert!(program.rest(format) == bytes);
}

/// parasol's own reader, as in a second parasol.
#[test]
#[ignore = "needs an X server of its own in DISPLAY"]
fn another_clipboard_reads_what_is_too_large_for_a_request() {
    let _guard = ONE_AT_A_TIME.lock();
    let (owner, reader) = (Owner::new(), Owner::new());
    let format = owner.inner.atoms.PNG__MIME;
    let bytes = pattern(LARGE, 0);
    owner.copy(bytes.clone(), format, ClipboardKind::Secondary);
    let pasted = reader.inner.read(&[format], ClipboardKind::Secondary);
    assert!(*pasted.unwrap().bytes == bytes);
}

/// The clipboard manager has as long as it goes on reading, as parasol ends.
#[test]
#[ignore = "needs an X server of its own in DISPLAY"]
fn the_clipboard_manager_gets_all_of_it_before_parasol_ends() {
    let _guard = ONE_AT_A_TIME.lock();
    let owner = Owner::new();
    let atoms = owner.inner.atoms;
    let format = atoms.PNG__MIME;
    let bytes = pattern(LARGE, 0);
    let manager = Program::new();
    manager.own(atoms.CLIPBOARD_MANAGER);
    owner.copy(bytes.clone(), format, ClipboardKind::Clipboard);

    let handover = std::thread::spawn({
        let inner = Arc::clone(&owner.inner);
        move || {
            inner.ask_clipboard_manager_to_request_our_data().unwrap();
            *inner.handover_state.lock() == ManagerHandoverState::Finished
        }
    });
    manager.answer_early();
    manager.begin(atoms.CLIPBOARD, format, LARGE);
    let mut pasted = Vec::new();
    loop {
        // All of the parts together take longer than the handover waits for a sign of life.
        std::thread::sleep(Duration::from_millis(8));
        let part = manager.part(format);
        if part.is_empty() {
            break;
        }
        pasted.extend(part);
    }
    assert!(pasted == bytes);
    assert!(handover.join().unwrap(), "parasol would have ended early");
}

/// A program may take any format of the list, and ask for no other.
#[test]
#[ignore = "needs an X server of its own in DISPLAY"]
fn everything_on_offer_can_be_had() {
    let _guard = ONE_AT_A_TIME.lock();
    let owner = Owner::new();
    let clipboard = Clipboard {
        inner: Arc::clone(&owner.inner),
    };
    let program = Program::new();
    let given = |type_: &str, bytes: &[u8]| Some((type_.to_owned(), bytes.to_vec()));
    // A marker, which the clipboard manager's specification has answered like this.
    let marker = ("SAVE_TARGETS".to_owned(), given("NULL", b""));

    let text = "short, 短い";
    let item = ClipboardItem::new_string(text.to_owned());
    for (kind, selection) in [
        (ClipboardKind::Clipboard, owner.inner.atoms.CLIPBOARD),
        (ClipboardKind::Primary, owner.inner.atoms.PRIMARY),
    ] {
        clipboard.set(&item, kind, WaitConfig::None).unwrap();
        let mut expected = vec![marker.clone()];
        expected.extend(
            [
                "UTF8_STRING",
                "text/plain;charset=utf-8",
                "text/plain;charset=UTF-8",
            ]
            .map(|format| (format.to_owned(), given(format, text.as_bytes()))),
        );
        assert_eq!(program.all_on_offer(selection), expected);
    }

    for format in ImageFormat::iter() {
        let image = Image::from_bytes(format, pattern(100, 0));
        let item = ClipboardItem::new_image(&image);
        clipboard
            .set(&item, ClipboardKind::Clipboard, WaitConfig::None)
            .unwrap();
        let type_ = format.mime_type();
        assert_eq!(
            program.all_on_offer(owner.inner.atoms.CLIPBOARD),
            [
                marker.clone(),
                (type_.to_owned(), given(type_, &image.bytes))
            ]
        );
    }
}

#[test]
#[ignore = "needs an X server of its own in DISPLAY"]
fn a_long_text_can_be_had_by_each_of_its_names() {
    let _guard = ONE_AT_A_TIME.lock();
    let owner = Owner::new();
    let atoms = owner.inner.atoms;
    let bytes = pattern(LARGE, 0);
    owner.copy(bytes.clone(), atoms.UTF8_STRING, ClipboardKind::Secondary);
    let program = Program::new();
    for target in [atoms.UTF8_STRING, atoms.UTF8_MIME_0, atoms.UTF8_MIME_1] {
        program.begin(atoms.SECONDARY, target, LARGE);
        // Each part has the type that was asked for.
        assert!(program.rest(target) == bytes);
    }
}

/// One that asks for the marker has not got the content yet.
#[test]
#[ignore = "needs an X server of its own in DISPLAY"]
fn the_marker_does_not_end_the_handover_to_the_clipboard_manager() {
    let _guard = ONE_AT_A_TIME.lock();
    let owner = Owner::new();
    let atoms = owner.inner.atoms;
    let manager = Program::new();
    manager.own(atoms.CLIPBOARD_MANAGER);
    owner.copy(
        b"text".to_vec(),
        atoms.UTF8_STRING,
        ClipboardKind::Clipboard,
    );
    let handover = std::thread::spawn({
        let inner = Arc::clone(&owner.inner);
        move || inner.ask_clipboard_manager_to_request_our_data()
    });
    manager.answer_early();
    manager.try_ask(atoms.CLIPBOARD, atoms.SAVE_TARGETS);
    // The answer goes out before the handover is thought about.
    manager.ask(atoms.CLIPBOARD, atoms.TARGETS);
    let state = || *owner.inner.handover_state.lock() == ManagerHandoverState::Finished;
    assert!(!state(), "parasol would have ended without giving the text");
    let (_, text) = manager.ask(atoms.CLIPBOARD, atoms.UTF8_STRING);
    assert_eq!(text, b"text");
    handover.join().unwrap().unwrap();
    assert!(state());
}
