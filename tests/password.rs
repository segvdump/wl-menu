//! Runs the real binary against a minimal fake compositor. All texts are made up.

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(20);

// Evdev codes (xkb code minus 8) of the keys in KEYMAP.
const ESC: u32 = 1;
const BACKSPACE: u32 = 14;
const ENTER: u32 = 28;
const F: u32 = 33;
const K: u32 = 37;
const E: u32 = 18;
const EURO: u32 = 6;
const DEAD_ACUTE: u32 = 40;

const KEYMAP: &str = r#"xkb_keymap {
xkb_keycodes "t" { minimum = 8; maximum = 255;
  <ESC> = 9; <BKSP> = 22; <RTRN> = 36; <F> = 41; <K> = 45; <E> = 26; <EURO> = 14; <ACUT> = 48; };
xkb_types "t" { type "ONE_LEVEL" { modifiers = none; map[none] = Level1; }; };
xkb_compatibility "t" { };
xkb_symbols "t" {
  key <ESC> { type = "ONE_LEVEL", [ Escape ] }; key <BKSP> { type = "ONE_LEVEL", [ BackSpace ] };
  key <RTRN> { type = "ONE_LEVEL", [ Return ] }; key <F> { type = "ONE_LEVEL", [ f ] };
  key <K> { type = "ONE_LEVEL", [ k ] }; key <E> { type = "ONE_LEVEL", [ e ] };
  key <EURO> { type = "ONE_LEVEL", [ EuroSign ] };
  key <ACUT> { type = "ONE_LEVEL", [ dead_acute ] }; };
};"#;

enum Then {
    Keys(&'static [u32]),
    CloseSurface,
    Disconnect,
}

/// The few Wayland messages wl-menu needs, written by hand on the socket.
struct Compositor {
    stream: UnixStream,
    names: HashMap<u32, &'static str>,
    keyboards: Vec<u32>,
    surface: u32,
    layer_surface: u32,
    exclusive: bool,
    attached: bool,
    configured: bool,
}

fn words(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|value| value.to_ne_bytes()).collect()
}

impl Compositor {
    fn send(&mut self, object: u32, opcode: u32, body: &[u8]) {
        let mut message = words(&[object, ((8 + body.len() as u32) << 16) | opcode]);
        message.extend_from_slice(body);
        // The client may already have exited after its last key.
        let _ = self.stream.write_all(&message);
    }

    fn send_keymap(&mut self, keyboard: u32) {
        let path = std::env::temp_dir().join(format!("wl-menu-keymap-{}-{keyboard}", unique()));
        std::fs::write(&path, format!("{KEYMAP}\0")).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        // wl_keyboard.keymap(format = xkb_v1, fd, size); the fd travels as ancillary data.
        let mut body = words(&[keyboard, 16 << 16, 1, KEYMAP.len() as u32 + 1]);
        unsafe {
            let mut iov = libc::iovec { iov_base: body.as_mut_ptr().cast(), iov_len: body.len() };
            let mut control = [0u64; 8];
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = libc::CMSG_SPACE(4) as _;
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(4) as _;
            libc::CMSG_DATA(cmsg).cast::<i32>().write_unaligned(file.as_raw_fd());
            assert_eq!(libc::sendmsg(self.stream.as_raw_fd(), &msg, 0), body.len() as isize);
        }
    }

    /// Handle one request; true once a frame is on screen.
    fn request(&mut self, object: u32, opcode: u32, body: &[u8]) -> bool {
        let arg = |index: usize| {
            u32::from_ne_bytes(body[index * 4..index * 4 + 4].try_into().unwrap())
        };
        match (self.names.get(&object).copied().unwrap_or(""), opcode) {
            ("display", 0) => {
                self.send(arg(0), 0, &words(&[0]));
                self.send(1, 1, &words(&[arg(0)]));
            }
            ("display", 1) => {
                self.names.insert(arg(0), "registry");
                let globals = ["wl_compositor", "wl_shm", "wl_seat", "zwlr_layer_shell_v1"];
                for (index, name) in globals.iter().enumerate() {
                    let mut body = words(&[index as u32, name.len() as u32 + 1]);
                    body.extend_from_slice(name.as_bytes());
                    body.push(0);
                    body.resize(body.len().next_multiple_of(4), 0);
                    body.extend_from_slice(&words(&[if *name == "wl_shm" { 1 } else { 4 }]));
                    self.send(arg(0), 0, &body);
                }
            }
            ("registry", 0) => {
                let id = arg(body.len() / 4 - 1);
                let name = ["compositor", "shm", "seat", "layer_shell"][arg(0) as usize];
                self.names.insert(id, name);
                if name == "seat" {
                    // Pointer and keyboard: makes the client bind the keyboard a second time.
                    self.send(id, 0, &words(&[3]));
                }
            }
            ("compositor", 0) => {
                self.surface = arg(0);
                self.names.insert(arg(0), "surface");
            }
            ("seat", 1) => {
                self.keyboards.push(arg(0));
                self.send_keymap(arg(0));
            }
            ("layer_shell", 0) => {
                self.layer_surface = arg(0);
                self.names.insert(arg(0), "layer_surface");
            }
            ("layer_surface", 4) => self.exclusive = arg(0) == 1,
            ("surface", 1) => self.attached = arg(0) != 0,
            ("surface", 6) if self.attached => return true,
            ("surface", 6) if !self.configured => {
                self.configured = true;
                self.send(self.layer_surface, 0, &words(&[1, 1000, 800]));
            }
            _ => {}
        }
        false
    }

    fn act(&mut self, then: &Then) {
        assert!(self.exclusive, "the prompt must take the keyboard exclusively");
        match then {
            Then::Keys(keys) => {
                for keyboard in self.keyboards.clone() {
                    self.send(keyboard, 1, &words(&[1, self.surface, 0]));
                }
                for key in *keys {
                    for pressed in [1, 0] {
                        for keyboard in self.keyboards.clone() {
                            self.send(keyboard, 3, &words(&[1, 0, *key, pressed]));
                        }
                    }
                }
            }
            Then::CloseSurface => self.send(self.layer_surface, 1, &[]),
            Then::Disconnect => self.stream.shutdown(std::net::Shutdown::Both).unwrap(),
        }
    }

    /// Serve one client until it disconnects; true if the prompt was drawn.
    fn serve(mut self, then: Then) -> bool {
        let mut pending = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut drawn = false;
        loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => return drawn,
                Err(err) if err.kind() == ErrorKind::ConnectionReset => return drawn,
                Ok(read) => pending.extend_from_slice(&chunk[..read]),
                Err(err) => panic!("client stuck: {err}"),
            }
            while pending.len() >= 8 {
                let object = u32::from_ne_bytes(pending[..4].try_into().unwrap());
                let head = u32::from_ne_bytes(pending[4..8].try_into().unwrap());
                let size = (head >> 16) as usize;
                if pending.len() < size {
                    break;
                }
                let message: Vec<u8> = pending.drain(..size).collect();
                if self.request(object, head & 0xffff, &message[8..]) && !drawn {
                    drawn = true;
                    self.act(&then);
                }
            }
        }
    }
}

fn unique() -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    format!("{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

struct Run {
    output: Output,
    drawn: bool,
    home: PathBuf,
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

/// Run `wl-menu --password` in an empty home with both debug traces requested.
fn ask(prompt: &str, then: Then) -> Run {
    let home = std::env::temp_dir().join(format!("wl-menu-test-{}", unique()));
    std::fs::create_dir_all(&home).unwrap();
    let socket = home.join("wayland");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let compose = home.join("compose");
    std::fs::write(&compose, "<dead_acute> <e> : \"é\"\n").unwrap();
    // Stands for a running daemon's socket: the prompt must leave it alone.
    std::fs::write(home.join("wl-menu.sock"), "daemon").unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_wl-menu"))
        .args(["--password", "--prompt", prompt])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_RUNTIME_DIR", &home)
        .env("XCOMPOSEFILE", &compose)
        .env("LC_ALL", "C.UTF-8")
        .env("WAYLAND_DISPLAY", &socket)
        .env_remove("WAYLAND_SOCKET")
        .env("WAYLAND_DEBUG", "1")
        .env("WL_MENU_DEBUG", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let start = Instant::now();
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(_) if start.elapsed() < TIMEOUT => std::thread::sleep(Duration::from_millis(5)),
            Err(err) => {
                let _ = child.kill();
                panic!("client did not connect: {err}");
            }
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    let compositor = Compositor {
        stream,
        names: HashMap::from([(1, "display")]),
        keyboards: Vec::new(),
        surface: 0,
        layer_surface: 0,
        exclusive: false,
        attached: false,
        configured: false,
    };
    let drawn = compositor.serve(then);
    Run { output: child.wait_with_output().unwrap(), drawn, home }
}

fn files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            files(&entry.path(), found);
        } else if kind.is_file() {
            found.push(entry.path());
        }
    }
}

#[test]
fn enter_prints_the_text_and_leaves_no_trace() {
    // "f", dead acute + "e", "k", "k", Backspace, euro sign.
    let run = ask(
        "Fake prompt:",
        Then::Keys(&[F, DEAD_ACUTE, E, K, K, BACKSPACE, EURO, ENTER]),
    );
    assert_eq!(run.output.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&run.output.stdout), "fék€\n");
    // Nothing at all on stderr, although both debug traces were requested.
    assert_eq!(String::from_utf8_lossy(&run.output.stderr), "");

    let mut found = Vec::new();
    files(&run.home, &mut found);
    for path in &found {
        let content = std::fs::read(path).unwrap();
        let text = "fék€".as_bytes();
        assert!(!content.windows(text.len()).any(|part| part == text), "{}", path.display());
    }
    assert!(!run.home.join("config").exists(), "no seed config in password mode");
    assert_eq!(std::fs::read(run.home.join("wl-menu.sock")).unwrap(), b"daemon");
}

#[test]
fn enter_on_an_empty_field_confirms_an_empty_line() {
    let run = ask("Fake prompt:", Then::Keys(&[ENTER]));
    assert_eq!(run.output.status.code(), Some(0));
    assert_eq!(run.output.stdout, b"\n");
}

#[test]
fn long_text_is_printed_whole() {
    let mut keys = vec![F; 100];
    keys.push(ENTER);
    let run = ask("Fake prompt:", Then::Keys(keys.leak()));
    assert_eq!(run.output.status.code(), Some(0));
    assert_eq!(run.output.stdout, format!("{}\n", "f".repeat(100)).as_bytes());
}

#[test]
fn escape_and_close_print_nothing() {
    for then in [Then::Keys(&[F, K, ESC]), Then::Keys(&[DEAD_ACUTE, ESC]), Then::CloseSurface] {
        let run = ask("Fake prompt:", then);
        assert!(run.drawn);
        assert_eq!(run.output.status.code(), Some(1));
        assert_eq!(run.output.stdout, b"");
        assert_eq!(String::from_utf8_lossy(&run.output.stderr), "");
    }
}

#[test]
fn lost_compositor_is_an_error() {
    let run = ask("Fake prompt:", Then::Disconnect);
    assert_eq!(run.output.status.code(), Some(2));
    assert_eq!(run.output.stdout, b"");
}

#[test]
fn multi_line_prompt_is_shown_and_an_oversized_one_refused() {
    let run = ask("- Fake line one\nline two\nline three:", Then::Keys(&[F, ENTER]));
    assert!(run.drawn);
    assert_eq!(run.output.stdout, b"f\n");

    let run = ask(&"line\n".repeat(200), Then::Keys(&[F, ENTER]));
    assert!(!run.drawn);
    assert_eq!(run.output.status.code(), Some(2));
    assert_eq!(run.output.stdout, b"");
}

#[test]
fn incomplete_or_mixed_arguments_are_rejected() {
    for args in [
        &["--password"][..],
        &["--prompt", "Fake"],
        &["--password", "--prompt", "Fake", "--daemon"],
        &["--password", "--prompt", "Fake", "ping"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_wl-menu"))
            .args(args)
            .env("WAYLAND_DISPLAY", "/nonexistent")
            .env("XDG_RUNTIME_DIR", "/nonexistent")
            .env_remove("WAYLAND_SOCKET")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("Usage"), "{args:?}");
    }
}
