//! Starting the program in a folder of its own, with nothing of the developer's
//! environment, and reading what it did.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use tempfile::TempDir;

/// In every made-up secret. No run may print it.
pub const SECRET: &str = "MADEUPSECRET";

/// A proxy that isn't there, so that a program that would reach a service can't.
pub const NO_PROXY_THERE: &str = "http://127.0.0.1:1";

/// Only against hanging: no run comes near it.
const LIMIT: Duration = Duration::from_secs(60);

/// Held while a pipe is made and handed over. On macOS a program started in between by
/// another test would inherit it, and hold it open.
static SPAWNING: Mutex<()> = Mutex::new(());

/// The program's home and working folder. The folder above holds an empty `.env`, which
/// ends the program's search for one there.
pub struct Scratch {
    root: TempDir,
}

impl Scratch {
    pub fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let scratch = Self { root };
        std::fs::create_dir(scratch.path("")).unwrap();
        scratch.write("../.env", "");
        scratch
    }

    /// `name` in the working folder, spelled as the program sees it.
    pub fn path(&self, name: &str) -> PathBuf {
        self.root
            .path()
            .canonicalize()
            .unwrap()
            .join("work")
            .join(name)
    }

    pub fn write(&self, name: &str, contents: impl AsRef<[u8]>) {
        std::fs::write(self.path(name), contents).unwrap();
    }

    /// Every file and folder in the working folder.
    pub fn files(&self) -> BTreeSet<String> {
        let top = self.path("");
        let mut found = BTreeSet::new();
        let mut folders = vec![top.clone()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                found.insert(path.strip_prefix(&top).unwrap().display().to_string());
                if path.is_dir() {
                    folders.push(path);
                }
            }
        }
        found
    }

    pub fn program<A: AsRef<OsStr>>(&self, args: impl IntoIterator<Item = A>) -> Program {
        let mut command = Command::new(env!("CARGO_BIN_EXE_saved-bookmark-sync"));
        #[expect(
            clippy::disallowed_methods,
            reason = "where a coverage run has the program write its counts"
        )]
        let coverage = std::env::var_os("LLVM_PROFILE_FILE");
        command
            .args(args)
            .current_dir(self.path(""))
            .env_clear()
            .envs(coverage.map(|file| ("LLVM_PROFILE_FILE", file)))
            .env("HOME", self.path(""))
            .env("HTTPS_PROXY", NO_PROXY_THERE)
            .stdin(Stdio::null());
        Program {
            command,
            unread: None,
        }
    }

    /// Run the program with `args`, split at spaces.
    pub fn run(&self, args: &str) -> Finished {
        self.program(args.split_whitespace()).run()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Output {
    Stdout,
    Stderr,
}

pub struct Program {
    command: Command,
    unread: Option<Output>,
}

impl Program {
    pub fn env(mut self, name: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.command.env(name, value);
        self
    }

    /// Give `output` to a reader that has already left.
    pub fn unread(self, output: Output) -> Self {
        Self {
            unread: Some(output),
            ..self
        }
    }

    fn start(&mut self) -> Running {
        let _spawning = SPAWNING.lock().unwrap();
        let pipe_for = |output| {
            if self.unread == Some(output) {
                let (reader, writer) = std::io::pipe().unwrap();
                drop(reader);
                Stdio::from(writer)
            } else {
                Stdio::piped()
            }
        };
        let (stdout, stderr) = (pipe_for(Output::Stdout), pipe_for(Output::Stderr));
        let child = self.command.stdout(stdout).stderr(stderr).spawn().unwrap();
        // It holds the write ends of those pipes, which `Running` waits for.
        self.command.stdout(Stdio::null()).stderr(Stdio::null());
        Running(child)
    }

    pub fn run(mut self) -> Finished {
        let mut running = self.start();
        let stdout = read_all(running.0.stdout.take());
        let stderr = read_all(running.0.stderr.take());
        let text_of = |output: Receiver<Vec<u8>>| {
            let bytes = output.recv_timeout(LIMIT);
            String::from_utf8(bytes.expect("the program ends in time")).unwrap()
        };
        let (stdout, stderr) = (text_of(stdout), text_of(stderr));
        let code = running.0.wait().unwrap().code();
        for text in [&stdout, &stderr] {
            assert!(!text.contains(SECRET), "a secret was printed: {text}");
        }
        Finished {
            code,
            stdout,
            stderr,
        }
    }

    /// Everything on stderr up to the first line that has `text`, where it is stopped.
    pub fn run_until(mut self, text: &str) -> String {
        let mut running = self.start();
        let stderr = BufReader::new(running.0.stderr.take().unwrap());
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            let mut lines = stderr.lines();
            lines.try_for_each(|line| sender.send(line.unwrap()))
        });
        let mut read = String::new();
        while !read.contains(text) {
            let line = lines.recv_timeout(LIMIT);
            read += &line.unwrap_or_else(|e| panic!("{e} before {text:?}: {read}"));
            read.push('\n');
        }
        assert!(!read.contains(SECRET), "a secret was printed: {read}");
        read
    }
}

/// All of `pipe`, once it is closed, which only the end of the program does.
fn read_all(pipe: Option<impl Read + Send + 'static>) -> Receiver<Vec<u8>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            pipe.read_to_end(&mut bytes).unwrap();
        }
        sender.send(bytes)
    });
    receiver
}

/// The program, stopped when a test gives up on it.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        if self.0.try_wait().unwrap().is_none() {
            self.0.kill().unwrap();
            self.0.wait().unwrap();
        }
    }
}

/// What a run came to.
#[derive(Debug, PartialEq, Eq)]
pub struct Finished {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Finished {
    #[track_caller]
    pub fn succeeded(self) -> Self {
        assert_eq!(self.code, Some(0), "{self:#?}");
        self
    }

    /// Assert that it failed with `code` and nothing on stdout, for the reason `last_line`.
    #[track_caller]
    pub fn assert_refused(&self, code: i32, last_line: &str) {
        assert_eq!(self.code, Some(code), "{self:#?}");
        assert_eq!(self.stdout, "", "{self:#?}");
        assert_eq!(self.stderr.lines().last(), Some(last_line), "{self:#?}");
    }
}

/// The mode bits of the file at `path`.
pub fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

pub fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}
