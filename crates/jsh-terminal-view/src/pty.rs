//! Optional `jsh-pty` transport adapter (enable with `--features pty`).
//!
//! Writes `HostEvent::Write` bytes to the PTY and applies `HostEvent::Resize` to the
//! ConPTY/Unix PTY master. Other events are ignored and return `false`.

use crate::HostEvent;

/// Apply one host event to a `jsh_pty::PtySession`, returning true if it was a transport
/// event that succeeded.
pub fn apply_host_event(pty: &mut jsh_pty::PtySession, event: &HostEvent) -> bool {
    match event {
        HostEvent::Write(bytes) => pty.write(bytes).is_ok(),
        HostEvent::Resize { cols, rows } => pty.resize(*cols, *rows).is_ok(),
        _ => false,
    }
}

/// Apply a batch of events to a PTY, returning the number of handled events.
pub fn apply_host_events<'a>(
    pty: &mut jsh_pty::PtySession,
    events: impl IntoIterator<Item = &'a HostEvent>,
) -> usize {
    events
        .into_iter()
        .filter(|event| apply_host_event(pty, event))
        .count()
}
