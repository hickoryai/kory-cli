//! `kory run --messaging-grant-stdin`: the host's messaging grant, one line on
//! standard input, so it never appears in an argument, the environment or a file.

use std::fmt;
use std::io::{ErrorKind, IsTerminal, Read};
use std::time::Duration;

use goose::acp::MessagingGrant;

const MAX_BYTES: usize = 1024;
const READ_LIMIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    Terminal,
    Unreadable,
    Closed,
    Empty,
    TooLong,
    Disallowed,
    TimedOut(Duration),
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Terminal => write!(f, "standard input is a terminal"),
            Self::Unreadable => write!(f, "standard input cannot be read"),
            Self::Closed => write!(f, "standard input closed before the end of the grant line"),
            Self::Empty => write!(f, "the grant line is empty"),
            Self::TooLong => write!(f, "the grant line is over {MAX_BYTES} bytes"),
            Self::Disallowed => write!(f, "the grant line has a character that is not allowed"),
            Self::TimedOut(limit) => {
                write!(
                    f,
                    "no grant line arrived within {} seconds",
                    limit.as_secs()
                )
            }
        }
    }
}

/// The grant for this run. A fault never stops the run: it goes on without
/// messaging, after one warning that says why and never quotes the input.
pub async fn from_stdin() -> MessagingGrant {
    goose::logging::withhold_protocol_messages();
    let stdin = std::io::stdin();
    let read = if stdin.is_terminal() {
        Err(Fault::Terminal)
    } else {
        read_within(stdin, READ_LIMIT).await
    };
    read.unwrap_or_else(|fault| {
        eprintln!("Warning: this run has no agent messaging: {fault}.");
        MessagingGrant::unavailable()
    })
}

/// The host may keep the pipe open, and a blocked read cannot be cancelled, so
/// it gets a thread that the process does not wait for.
async fn read_within(
    input: impl Read + Send + 'static,
    limit: Duration,
) -> Result<MessagingGrant, Fault> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = sender.send(read_line(input));
    });
    match tokio::time::timeout(limit, receiver).await {
        Ok(read) => read.unwrap_or(Err(Fault::Unreadable)),
        Err(_) => Err(Fault::TimedOut(limit)),
    }
}

fn read_line(mut input: impl Read) -> Result<MessagingGrant, Fault> {
    let mut line = Vec::new();
    let mut byte = [0];
    loop {
        match input.read(&mut byte) {
            Ok(0) => return Err(Fault::Closed),
            Ok(_) if byte[0] == b'\n' => break,
            Ok(_) if line.len() == MAX_BYTES => return Err(Fault::TooLong),
            Ok(_) => line.push(byte[0]),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => return Err(Fault::Unreadable),
        }
    }
    if line.is_empty() {
        return Err(Fault::Empty);
    }
    if !line.iter().all(u8::is_ascii_graphic) {
        return Err(Fault::Disallowed);
    }
    let grant = std::str::from_utf8(&line).map_err(|_| Fault::Disallowed)?;
    Ok(MessagingGrant::new(grant))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(text: &str) -> Result<MessagingGrant, Fault> {
        Ok(MessagingGrant::new(text))
    }

    #[test]
    fn one_visible_ascii_line_is_the_grant() {
        assert_eq!(read_line(&b"id.~sig!\nlater bytes"[..]), grant("id.~sig!"));
        let longest = "g".repeat(MAX_BYTES);
        assert_eq!(
            read_line(format!("{longest}\n").as_bytes()),
            grant(&longest)
        );
        for (input, fault) in [
            (String::new(), Fault::Closed),
            ("grant".into(), Fault::Closed),
            ("\n".into(), Fault::Empty),
            (format!("{longest}g\n"), Fault::TooLong),
            ("a b\n".into(), Fault::Disallowed),
            ("a\tb\n".into(), Fault::Disallowed),
            ("grant\r\n".into(), Fault::Disallowed),
            ("a\u{7f}\n".into(), Fault::Disallowed),
            ("grànt\n".into(), Fault::Disallowed),
        ] {
            assert_eq!(read_line(input.as_bytes()), Err(fault), "{input:?}");
        }
    }

    #[test]
    fn a_failed_read_is_reported() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("broken"))
            }
        }
        assert_eq!(read_line(Broken), Err(Fault::Unreadable));
    }

    #[tokio::test]
    async fn an_open_silent_input_is_given_up_after_the_limit() {
        struct Silent(std::sync::mpsc::Receiver<()>);
        impl Read for Silent {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                let _ = self.0.recv();
                Ok(0)
            }
        }
        let (_open, silent) = std::sync::mpsc::channel();
        let limit = Duration::from_millis(50);
        assert_eq!(
            read_within(Silent(silent), limit).await,
            Err(Fault::TimedOut(limit))
        );
    }

    #[test]
    fn debug_output_hides_the_grant() {
        assert_eq!(
            format!("{:?}", grant("secret")),
            "Ok(MessagingGrant(<redacted>))"
        );
    }
}
