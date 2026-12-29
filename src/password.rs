//! One-shot masked prompt (`--password`): input buffer, key handling and output.

use crate::config::{self, Config};
use crate::wayland;
use std::io::Write;
use std::os::fd::AsFd;
use std::path::PathBuf;
use xkbcommon::xkb::{self, compose, Keysym};

const LOG_PREFIX: &str = "wl-menu";
/// Longest accepted text in bytes: OpenSSH reads at most 1023 bytes from an askpass program.
const MAX_LEN: usize = 1023;

/// Show the prompt and return the exit code: 0 confirmed, 1 cancelled, 2 failed.
pub fn run(prompt: &str, config_path: Option<PathBuf>) -> i32 {
    harden_process();
    // An explicit path keeps Config::load from writing the seed file.
    let path = config_path.unwrap_or_else(config::default_config_path);
    let mut config = Config::load(Some(&path));
    // The prompt needs the theme only: no menu, so no `when` commands are run.
    config.menu_path = PathBuf::from("/dev/null");

    match wayland::run_password(config, PasswordPrompt::new(prompt)) {
        Ok(Some(mut secret)) => match secret.write_line() {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("{LOG_PREFIX}: cannot write to stdout: {err}");
                2
            }
        },
        Ok(None) => 1,
        Err(()) => {
            eprintln!("{LOG_PREFIX}: password prompt failed");
            2
        }
    }
}

/// Keep typed keys out of debug traces and core dumps. Call before connecting to Wayland.
fn harden_process() {
    // Both traces print every key press.
    std::env::remove_var("WAYLAND_DEBUG");
    std::env::remove_var("WL_MENU_DEBUG");
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) };
}

/// Overwrite with zeros in a way the compiler cannot drop.
fn wipe(bytes: &mut [u8]) {
    for byte in bytes {
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// Typed text. Never reallocates, so no stale copy is left behind, and is wiped on drop.
pub struct Secret(Vec<u8>);

impl Secret {
    fn new() -> Self {
        // One extra byte for the newline added by write_line.
        let buf: Vec<u8> = Vec::with_capacity(MAX_LEN + 1);
        // Best effort: keep the buffer out of swap.
        unsafe { libc::mlock(buf.as_ptr().cast(), buf.capacity()) };
        Self(buf)
    }

    /// Append the printable characters of `text`, then wipe it.
    fn push(&mut self, text: String) {
        for ch in text.chars().filter(|ch| !ch.is_control()) {
            if self.0.len() + ch.len_utf8() > MAX_LEN {
                break;
            }
            let mut utf8 = [0u8; 4];
            self.0.extend_from_slice(ch.encode_utf8(&mut utf8).as_bytes());
            wipe(&mut utf8);
        }
        wipe(&mut text.into_bytes());
    }

    fn pop(&mut self) {
        let start = self.0.iter().rposition(|byte| !is_continuation(*byte)).unwrap_or(0);
        wipe(&mut self.0[start..]);
        self.0.truncate(start);
    }

    fn chars(&self) -> usize {
        self.0.iter().filter(|byte| !is_continuation(**byte)).count()
    }

    /// Write the text and a newline through a raw file: std's stdout keeps its own buffer.
    fn write_line(&mut self) -> std::io::Result<()> {
        let mut out = std::fs::File::from(std::io::stdout().as_fd().try_clone_to_owned()?);
        self.0.push(b'\n');
        out.write_all(&self.0)
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

/// True for the second and later bytes of a UTF-8 character.
fn is_continuation(byte: u8) -> bool {
    byte & 0xC0 == 0x80
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Status {
    Typing,
    Confirmed,
    Cancelled,
    Failed,
}

pub struct PasswordPrompt {
    pub text: String,
    pub status: Status,
    secret: Secret,
    compose: Option<compose::State>,
}

impl PasswordPrompt {
    pub fn new(prompt: &str) -> Self {
        Self {
            text: plain_text(prompt),
            status: Status::Typing,
            secret: Secret::new(),
            compose: compose_state(),
        }
    }

    pub fn typed_chars(&self) -> usize {
        self.secret.chars()
    }

    pub fn into_secret(self) -> Secret {
        self.secret
    }

    /// Handle one key press; `text` is what the key types without compose.
    pub fn press(&mut self, sym: Keysym, text: String) {
        if self.status != Status::Typing {
            return self.discard(text);
        }
        match sym {
            Keysym::Escape => self.status = Status::Cancelled,
            Keysym::Return | Keysym::KP_Enter => self.status = Status::Confirmed,
            Keysym::BackSpace => {
                // During a compose sequence, Backspace drops the sequence only.
                if !self.reset_compose() {
                    self.secret.pop();
                }
            }
            _ => match self.feed_compose(sym) {
                compose::Status::Nothing => self.secret.push(text),
                compose::Status::Composed => {
                    self.discard(text);
                    if let Some(composed) = self.compose.as_ref().and_then(|state| state.utf8()) {
                        self.secret.push(composed);
                    }
                }
                compose::Status::Composing | compose::Status::Cancelled => self.discard(text),
            },
        }
    }

    fn discard(&self, text: String) {
        wipe(&mut text.into_bytes());
    }

    fn feed_compose(&mut self, sym: Keysym) -> compose::Status {
        let Some(state) = &mut self.compose else {
            return compose::Status::Nothing;
        };
        match state.feed(sym) {
            // Modifiers do not advance the sequence: the status is still the previous key's.
            compose::FeedResult::Ignored => compose::Status::Nothing,
            compose::FeedResult::Accepted => state.status(),
        }
    }

    /// Drop a pending compose sequence; true if there was one.
    fn reset_compose(&mut self) -> bool {
        let Some(state) = &mut self.compose else {
            return false;
        };
        let pending = state.status() == compose::Status::Composing;
        state.reset();
        pending
    }
}

/// Compose table of the user's locale, for dead keys and the Compose key.
fn compose_state() -> Option<compose::State> {
    let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .filter_map(std::env::var_os)
        .find(|value| !value.is_empty())
        .unwrap_or_else(|| "C".into());
    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let table =
        compose::Table::new_from_locale(&context, &locale, compose::COMPILE_NO_FLAGS).ok()?;
    Some(compose::State::new(&table, compose::STATE_NO_FLAGS))
}

/// Keep line breaks, turn tabs into spaces and drop other control characters.
fn plain_text(prompt: &str) -> String {
    prompt
        .trim_end()
        .chars()
        .map(|ch| if ch == '\t' { ' ' } else { ch })
        .filter(|ch| *ch == '\n' || !ch.is_control())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_edits_whole_characters_and_never_reallocates() {
        let mut secret = Secret::new();
        let start = secret.0.as_ptr();
        secret.push("a€\r\u{16}é".into());
        assert_eq!(secret.0, "a€é".as_bytes());
        assert_eq!(secret.chars(), 3);
        secret.pop();
        secret.pop();
        assert_eq!(secret.0, b"a");
        secret.pop();
        secret.pop();
        assert_eq!(secret.chars(), 0);

        secret.push("€".repeat(MAX_LEN));
        assert_eq!(secret.0.len(), MAX_LEN / 3 * 3);
        secret.0.push(b'\n');
        assert_eq!(secret.0.as_ptr(), start);
    }

    #[test]
    fn wipe_zeroes_every_byte() {
        let mut bytes = *b"fake-text";
        wipe(&mut bytes);
        assert_eq!(bytes, [0; 9]);
    }

    #[test]
    fn keys_after_the_answer_are_ignored() {
        let mut prompt = PasswordPrompt::new("Fake");
        prompt.press(Keysym::a, "a".into());
        prompt.press(Keysym::Return, "\r".into());
        prompt.press(Keysym::b, "b".into());
        prompt.press(Keysym::Escape, String::new());
        assert_eq!(prompt.status, Status::Confirmed);
        assert_eq!(prompt.into_secret().0, b"a");
    }

    #[test]
    fn prompt_keeps_lines_and_drops_control_characters() {
        assert_eq!(plain_text("one\r\n\ttwo\u{1b}[31m\n"), "one\n two[31m");
    }
}
