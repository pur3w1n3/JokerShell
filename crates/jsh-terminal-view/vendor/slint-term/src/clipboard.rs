use std::io;

/// Hosts may replace the desktop clipboard, including with an in-memory provider for tests.
pub trait ClipboardProvider {
    fn read(&mut self) -> io::Result<String>;
    fn write(&mut self, text: String) -> io::Result<()>;
}
#[derive(Default)]
pub(crate) struct SystemClipboard(Option<arboard::Clipboard>);
impl SystemClipboard {
    fn handle(&mut self) -> io::Result<&mut arboard::Clipboard> {
        if self.0.is_none() {
            self.0 = Some(arboard::Clipboard::new().map_err(io::Error::other)?);
        }
        Ok(self.0.as_mut().unwrap())
    }
}
impl ClipboardProvider for SystemClipboard {
    fn read(&mut self) -> io::Result<String> {
        self.handle()?.get_text().map_err(io::Error::other)
    }
    fn write(&mut self, text: String) -> io::Result<()> {
        self.handle()?.set_text(text).map_err(io::Error::other)
    }
}
