// Modified for parasol: drags of a value within the application (PAR-4).
// Modified for parasol: images are written to the clipboard (PAR-56), and a
// program that does not hand over what is pasted is asked once (PAR-46).
use std::{
    io::{ErrorKind, Write},
    os::fd::{AsRawFd, BorrowedFd, OwnedFd},
    time::Duration,
};

use calloop::{LoopHandle, PostAction};
use filedescriptor::{FileDescriptor, Pipe};
use strum::IntoEnumIterator;
use wayland_client::{Connection, protocol::wl_data_offer::WlDataOffer};
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1;

use crate::linux::platform::{PIPE_READ_TIMEOUT, clipboard_image, read_fd_with_timeout};
use gpui::{ClipboardEntry, ClipboardItem, Image, ImageFormat, hash};

/// Text mime types that we'll offer to other programs.
pub(crate) const TEXT_MIME_TYPES: [&str; 3] =
    ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
pub(crate) const FILE_LIST_MIME_TYPE: &str = "text/uri-list";
/// Marks a drag of a value that stays in this application, and carries no data.
pub(crate) const DRAGGED_VALUE_MIME_TYPE: &str = "application/x-gpui-dragged-value";

/// Text mime types that we'll accept from other programs.
pub(crate) const ALLOWED_TEXT_MIME_TYPES: [&str; 2] = ["text/plain;charset=utf-8", "UTF8_STRING"];

pub(crate) struct Clipboard {
    connection: Connection,
    loop_handle: LoopHandle<'static, ()>,
    self_mime: String,

    // Internal clipboard
    contents: Option<ClipboardItem>,
    primary_contents: Option<ClipboardItem>,

    // External clipboard
    cached_read: Option<ClipboardItem>,
    current_offer: Option<DataOffer<WlDataOffer>>,
    cached_primary_read: Option<ClipboardItem>,
    current_primary_offer: Option<DataOffer<ZwpPrimarySelectionOfferV1>>,
}

pub(crate) trait ReceiveData {
    fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>);
}

impl ReceiveData for WlDataOffer {
    fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) {
        self.receive(mime_type, fd);
    }
}

impl ReceiveData for ZwpPrimarySelectionOfferV1 {
    fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) {
        self.receive(mime_type, fd);
    }
}

#[derive(Clone, Debug)]
/// Wrapper for `WlDataOffer` and `ZwpPrimarySelectionOfferV1`, used to help track mime types.
pub(crate) struct DataOffer<T: ReceiveData> {
    pub(super) inner: T,
    mime_types: Vec<String>,
}

impl<T: ReceiveData> DataOffer<T> {
    pub(super) fn new(offer: T) -> Self {
        Self {
            inner: offer,
            mime_types: Vec::new(),
        }
    }

    pub(super) fn add_mime_type(&mut self, mime_type: String) {
        self.mime_types.push(mime_type)
    }

    pub(crate) fn has_mime_type(&self, mime_type: &str) -> bool {
        self.mime_types.iter().any(|t| t == mime_type)
    }

    /// The text, or else the image. Whoever does not hand over one of them does
    /// not hand over the next either, and the main thread waits for each.
    fn read(&self, connection: &Connection, timeout: Duration) -> Option<ClipboardItem> {
        let item = match self.read_text(connection, timeout) {
            Ok(None) => self.read_image(connection, timeout),
            item => item,
        };
        item.unwrap_or_else(|err| {
            log::error!("error reading clipboard pipe: {err:?}");
            None
        })
    }

    fn read_bytes(
        &self,
        connection: &Connection,
        mime_type: &str,
        timeout: Duration,
    ) -> anyhow::Result<Vec<u8>> {
        let pipe = Pipe::new().unwrap();
        self.inner.receive_data(mime_type.to_string(), unsafe {
            BorrowedFd::borrow_raw(pipe.write.as_raw_fd())
        });
        let fd = pipe.read;
        drop(pipe.write);

        connection.flush().unwrap();

        read_fd_with_timeout(fd, timeout)
    }

    fn read_text(
        &self,
        connection: &Connection,
        timeout: Duration,
    ) -> anyhow::Result<Option<ClipboardItem>> {
        let Some(mime_type) = self.mime_types.iter().find(|&mime_type| {
            ALLOWED_TEXT_MIME_TYPES
                .iter()
                .any(|&allowed| allowed == mime_type)
        }) else {
            return Ok(None);
        };
        let bytes = self.read_bytes(connection, mime_type, timeout)?;
        let text_content = match String::from_utf8(bytes) {
            Ok(content) => content,
            Err(e) => {
                log::error!("Failed to convert clipboard content to UTF-8: {}", e);
                return Ok(None);
            }
        };

        // Normalize the text to unix line endings, otherwise
        // copying from eg: firefox inserts a lot of blank
        // lines, and that is super annoying.
        let result = text_content.replace("\r\n", "\n");
        Ok(Some(ClipboardItem::new_string(result)))
    }

    fn read_image(
        &self,
        connection: &Connection,
        timeout: Duration,
    ) -> anyhow::Result<Option<ClipboardItem>> {
        for format in ImageFormat::iter() {
            let mime_type = format.mime_type();
            if !self.has_mime_type(mime_type) {
                continue;
            }

            let bytes = self.read_bytes(connection, mime_type, timeout)?;
            let id = hash(&bytes);
            return Ok(Some(ClipboardItem {
                entries: vec![ClipboardEntry::Image(Image { format, bytes, id })],
            }));
        }
        Ok(None)
    }
}

impl Clipboard {
    pub(super) fn new(connection: Connection, loop_handle: LoopHandle<'static, ()>) -> Self {
        Self {
            connection,
            loop_handle,
            self_mime: format!("pid/{}", std::process::id()),

            contents: None,
            primary_contents: None,

            cached_read: None,
            current_offer: None,
            cached_primary_read: None,
            current_primary_offer: None,
        }
    }

    pub(super) fn set(&mut self, item: ClipboardItem) {
        self.contents = Some(item);
    }

    pub(super) fn set_primary(&mut self, item: ClipboardItem) {
        self.primary_contents = Some(item);
    }

    pub(super) fn set_offer(&mut self, data_offer: Option<DataOffer<WlDataOffer>>) {
        self.cached_read = None;
        self.current_offer = data_offer;
    }

    pub(super) fn set_primary_offer(
        &mut self,
        data_offer: Option<DataOffer<ZwpPrimarySelectionOfferV1>>,
    ) {
        self.cached_primary_read = None;
        self.current_primary_offer = data_offer;
    }

    pub(super) fn self_mime(&self) -> String {
        self.self_mime.clone()
    }

    /// The mime types to offer for `item`: its image's, then text.
    pub(super) fn mime_types(item: &ClipboardItem) -> Vec<String> {
        let mut types = Vec::new();
        if let Some(image) = clipboard_image(item) {
            types.push(image.format.mime_type().to_string());
        }
        if item.text().is_some() {
            types.extend(TEXT_MIME_TYPES.map(str::to_owned));
        }
        types
    }

    pub(super) fn send(&self, mime_type: String, fd: OwnedFd) {
        let Some(contents) = self.contents.as_ref() else {
            return;
        };
        if let Some(image) = clipboard_image(contents)
            && image.format.mime_type() == mime_type
        {
            self.send_bytes(fd, image.bytes.clone());
        } else if TEXT_MIME_TYPES.contains(&mime_type.as_str())
            && let Some(text) = contents.text()
        {
            self.send_bytes(fd, text.into_bytes());
        }
    }

    pub(super) fn send_primary(&self, _mime_type: String, fd: OwnedFd) {
        if let Some(text) = self
            .primary_contents
            .as_ref()
            .and_then(|contents| contents.text())
        {
            self.send_bytes(fd, text.as_bytes().to_owned());
        }
    }

    pub(super) fn read(&mut self) -> Option<ClipboardItem> {
        let offer = self.current_offer.as_ref()?;
        if let Some(cached) = self.cached_read.clone() {
            return Some(cached);
        }

        if offer.has_mime_type(&self.self_mime) {
            return self.contents.clone();
        }

        let item = offer.read(&self.connection, PIPE_READ_TIMEOUT)?;

        self.cached_read = Some(item.clone());
        Some(item)
    }

    pub(super) fn read_primary(&mut self) -> Option<ClipboardItem> {
        let offer = self.current_primary_offer.as_ref()?;
        if let Some(cached) = self.cached_primary_read.clone() {
            return Some(cached);
        }

        if offer.has_mime_type(&self.self_mime) {
            return self.primary_contents.clone();
        }

        let item = offer.read(&self.connection, PIPE_READ_TIMEOUT)?;

        self.cached_primary_read = Some(item.clone());
        Some(item)
    }

    pub(super) fn send_bytes(&self, fd: OwnedFd, bytes: Vec<u8>) {
        // The program that pastes made the pipe, usually a blocking one, and an image is more than
        // a pipe holds: writing would keep the event loop until that program has read it all.
        let mut fd = FileDescriptor::new(fd);
        if let Err(err) = fd.set_non_blocking(true) {
            log::error!("cannot write to a clipboard pipe without blocking: {err}");
            return;
        }
        let mut written = 0;
        self.loop_handle
            .insert_source(
                calloop::generic::Generic::new(fd, calloop::Interest::WRITE, calloop::Mode::Level),
                move |_, fd, _| {
                    let fd = unsafe { fd.get_mut() };
                    loop {
                        match fd.write(&bytes[written..]) {
                            Ok(n) if written + n == bytes.len() => {
                                written += n;
                                break Ok(PostAction::Remove);
                            }
                            Ok(n) => written += n,
                            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                                break Ok(PostAction::Continue);
                            }
                            Err(_) => break Ok(PostAction::Remove),
                        }
                    }
                },
            )
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use calloop::EventLoop;
    use std::{
        cell::RefCell, fs::File, io::Read, os::unix::net::UnixStream, sync::mpsc, time::Instant,
    };

    fn png(bytes: Vec<u8>) -> Image {
        Image::from_bytes(ImageFormat::Png, bytes)
    }

    #[test]
    fn an_image_is_offered_in_its_own_format_and_text_as_text() {
        let image = ClipboardItem::new_image(&png(vec![1, 2, 3]));
        assert_eq!(Clipboard::mime_types(&image), ["image/png"]);
        let text = ClipboardItem::new_string("hello".into());
        assert_eq!(Clipboard::mime_types(&text), TEXT_MIME_TYPES);
        let both = ClipboardItem {
            entries: vec![
                ClipboardEntry::from("hello".to_owned()),
                png(vec![1, 2, 3]).into(),
            ],
        };
        assert_eq!(
            Clipboard::mime_types(&both),
            [&["image/png"][..], &TEXT_MIME_TYPES[..]].concat()
        );
    }

    /// A program that hands over what is in `data`, and for any other type
    /// keeps the pipe without a word.
    #[derive(Default)]
    struct Source {
        data: Vec<(&'static str, &'static [u8])>,
        asked: RefCell<Vec<String>>,
        kept: RefCell<Vec<File>>,
    }

    impl ReceiveData for Source {
        fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) {
            let mut pipe = File::from(fd.try_clone_to_owned().unwrap());
            match self.data.iter().find(|(kind, _)| *kind == mime_type) {
                Some((_, bytes)) => pipe.write_all(bytes).unwrap(),
                None => self.kept.borrow_mut().push(pipe),
            }
            self.asked.borrow_mut().push(mime_type);
        }
    }

    /// What is pasted, and the types that were asked for.
    fn pasted(source: Source, types: &[&str]) -> (Option<ClipboardItem>, Vec<String>) {
        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let mut offer = DataOffer::new(source);
        for kind in types {
            offer.add_mime_type((*kind).to_owned());
        }
        let item = offer.read(&connection, Duration::from_millis(50));
        (item, offer.inner.asked.take())
    }

    #[test]
    fn a_program_that_does_not_answer_is_asked_once() {
        let types = ["image/png", "image/jpeg", "UTF8_STRING", "image/webp"];
        let (item, asked) = pasted(Source::default(), &types);
        assert_eq!((item, asked), (None, vec!["UTF8_STRING".to_owned()]));
        let (item, asked) = pasted(Source::default(), &types[..2]);
        assert!(item.is_none());
        assert_eq!(asked.len(), 1, "{asked:?}");
    }

    #[test]
    fn what_is_no_text_is_pasted_as_an_image() {
        let source = Source {
            data: vec![("UTF8_STRING", b"\xff"), ("image/png", b"png")],
            ..Source::default()
        };
        let (item, _) = pasted(source, &["UTF8_STRING", "image/png"]);
        assert_eq!(
            item.as_ref().and_then(clipboard_image).unwrap().bytes,
            b"png"
        );
    }

    /// What a program gets that asks for each of `mime_types` while `item` is on the clipboard,
    /// and only starts to read once it is asked to send.
    fn received(item: ClipboardItem, mime_types: &[&'static str]) -> Vec<Vec<u8>> {
        let mime_types = mime_types.to_vec();
        let (done, result) = mpsc::channel();
        // In a thread of its own: a write that waits for the reader would never return.
        std::thread::spawn(move || {
            let (client, _server) = UnixStream::pair().unwrap();
            let mut event_loop = EventLoop::<()>::try_new().unwrap();
            let mut clipboard = Clipboard::new(
                Connection::from_socket(client).unwrap(),
                event_loop.handle(),
            );
            clipboard.set(item);
            let received = mime_types.iter().map(|mime_type| {
                let (mut reader, writer) = std::io::pipe().unwrap();
                clipboard.send((*mime_type).to_owned(), writer.into());
                event_loop.dispatch(Some(Duration::ZERO), &mut ()).unwrap();
                let reading = std::thread::spawn(move || {
                    let mut bytes = Vec::new();
                    reader.read_to_end(&mut bytes).unwrap();
                    bytes
                });
                let deadline = Instant::now() + Duration::from_secs(5);
                while !reading.is_finished() && Instant::now() < deadline {
                    event_loop
                        .dispatch(Some(Duration::from_millis(10)), &mut ())
                        .unwrap();
                }
                assert!(reading.is_finished(), "{mime_type} never ended");
                reading.join().unwrap()
            });
            done.send(received.collect::<Vec<_>>()).ok();
        });
        result
            .recv_timeout(Duration::from_secs(10))
            .expect("sending waits for the program that reads")
    }

    #[test]
    fn each_type_gets_its_own_bytes() {
        let item = ClipboardItem {
            entries: vec![
                ClipboardEntry::from("hello".to_owned()),
                png(vec![1, 2, 3]).into(),
            ],
        };
        assert_eq!(
            received(item, &["image/png", "UTF8_STRING", "image/jpeg"]),
            [&[1, 2, 3][..], b"hello", b""]
        );
    }

    #[test]
    fn a_large_image_does_not_wait_for_a_slow_reader() {
        // Many times what a pipe holds.
        let bytes: Vec<u8> = (0..4 << 20).map(|i: u32| (i / 7) as u8).collect();
        let item = ClipboardItem::new_image(&png(bytes.clone()));
        assert!(received(item, &["image/png"]) == [bytes]);
    }
}
