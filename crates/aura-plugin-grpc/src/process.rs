use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use async_trait::async_trait;
use rustix::process::{Pid, Signal};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};

use crate::log::PROCESS_LOG_TARGET;

const MAX_OUTPUT_LINE_LEN: usize = 64 * 1024;

pub(crate) struct Launch {
    pub(crate) entry: String,
    pub(crate) program: PathBuf,
    /// The process's whole environment.
    pub(crate) env: Vec<(OsString, OsString)>,
}

/// Starts a plugin's processes. Tests start in-process fakes in their place.
pub(crate) trait Launcher: Send + Sync + 'static {
    fn launch(&self, launch: &Launch) -> std::io::Result<Box<dyn Process>>;
}

#[async_trait]
pub(crate) trait Process: Send {
    /// Says how the process exited.
    async fn wait(&mut self) -> String;

    fn terminate(&mut self);

    fn kill(&mut self);
}

/// Starts plugins as operating-system processes.
pub(crate) struct Os;

impl Launcher for Os {
    /// Runs the plugin in a process group of its own, so the host's signals
    /// reach its children and a terminal's reach none of them.
    fn launch(&self, launch: &Launch) -> std::io::Result<Box<dyn Process>> {
        let mut command = tokio::process::Command::new(&launch.program);
        command
            .env_clear()
            .envs(launch.env.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        let mut child = command.spawn()?;
        let lifeline = child.stdin.take();
        if let Some(stdout) = child.stdout.take() {
            log_output(launch.entry.clone(), "stdout", stdout);
        }
        if let Some(stderr) = child.stderr.take() {
            log_output(launch.entry.clone(), "stderr", stderr);
        }
        let group = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw);
        Ok(Box::new(OsProcess {
            child,
            group,
            _lifeline: lifeline,
        }))
    }
}

struct OsProcess {
    child: tokio::process::Child,
    group: Option<Pid>,
    /// Close-on-exec, so the plugin reads end of file once the host lets go of
    /// the process or is gone.
    _lifeline: Option<tokio::process::ChildStdin>,
}

impl OsProcess {
    /// Signals the whole group, also once the plugin itself has exited, so
    /// children that outlive it still get the signal. A group whose members
    /// have all gone answers with an error, which changes nothing.
    fn signal(&self, signal: Signal) {
        if let Some(group) = self.group {
            let _ = rustix::process::kill_process_group(group, signal);
        }
    }
}

#[async_trait]
impl Process for OsProcess {
    async fn wait(&mut self) -> String {
        let status = self.child.wait().await;
        match status {
            Ok(status) => status.to_string(),
            Err(error) => format!("its exit could not be read: {error}"),
        }
    }

    fn terminate(&mut self) {
        self.signal(Signal::TERM);
    }

    fn kill(&mut self) {
        self.signal(Signal::KILL);
    }
}

impl Drop for OsProcess {
    /// `kill_on_drop` reaches the process alone.
    fn drop(&mut self) {
        self.kill();
    }
}

/// Cuts and marks a line longer than `MAX_OUTPUT_LINE_LEN`.
fn log_output(
    entry: String,
    stream: &'static str,
    output: impl AsyncRead + Unpin + Send + 'static,
) {
    tokio::spawn(async move {
        let mut output = BufReader::new(output);
        let mut line = Vec::new();
        loop {
            line.clear();
            let limit = u64::try_from(MAX_OUTPUT_LINE_LEN).unwrap_or(u64::MAX);
            match (&mut output).take(limit).read_until(b'\n', &mut line).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let mut cut = 0;
            if line.last() != Some(&b'\n') && line.len() == MAX_OUTPUT_LINE_LEN {
                cut = skip_line(&mut output).await;
            }
            while matches!(line.last(), Some(b'\n' | b'\r')) {
                line.pop();
            }
            let text = String::from_utf8_lossy(&line);
            if cut > 0 {
                tracing::info!(
                    target: PROCESS_LOG_TARGET,
                    %entry,
                    stream,
                    "{text} [cut {cut} bytes]"
                );
            } else {
                tracing::info!(target: PROCESS_LOG_TARGET, %entry, stream, "{text}");
            }
        }
    });
}

async fn skip_line(output: &mut BufReader<impl AsyncRead + Unpin>) -> usize {
    let mut skipped = 0;
    loop {
        let (consumed, done) = match output.fill_buf().await {
            Ok([]) | Err(_) => return skipped,
            Ok(available) => match available.iter().position(|byte| *byte == b'\n') {
                Some(end) => (end + 1, true),
                None => (available.len(), false),
            },
        };
        output.consume(consumed);
        skipped += consumed - usize::from(done);
        if done {
            return skipped;
        }
    }
}

pub(crate) fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

/// As `sha256:{hex}`.
pub(crate) fn digest(program: &Path) -> std::io::Result<String> {
    use std::io::Read;

    use sha2::{Digest, Sha256};

    let mut file = std::fs::File::open(program)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let hex: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(format!("sha256:{hex}"))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// An executable shell script in `dir` that runs `body`.
    fn script(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let program = dir.join("plugin.sh");
        std::fs::write(&program, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        program
    }

    #[test]
    fn only_an_executable_file_is_executable() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("bot");
        std::fs::write(&program, "#!/bin/sh\n").unwrap();

        assert!(!is_executable(&program));
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        assert!(is_executable(&program));
        assert!(!is_executable(dir.path()));
        assert!(!is_executable(&dir.path().join("none")));
    }

    #[test]
    fn the_digest_names_the_programs_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("bot");
        std::fs::write(&program, "abc").unwrap();

        assert_eq!(
            digest(&program).unwrap(),
            "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(digest(&dir.path().join("none")).is_err());
    }

    #[tokio::test]
    async fn a_process_runs_with_the_environment_it_is_given_alone() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("env");
        let launch = Launch {
            entry: "e".to_owned(),
            program: script(dir.path(), &format!("/usr/bin/env > {}", out.display())),
            env: vec![("ONLY".into(), "this".into())],
        };

        let mut process = Os.launch(&launch).unwrap();
        let status = tokio::time::timeout(Duration::from_secs(10), process.wait())
            .await
            .unwrap();

        assert!(status.contains("exit status: 0"), "{status}");
        let env = std::fs::read_to_string(&out).unwrap();
        assert!(env.contains("ONLY=this"), "{env}");
        assert!(!env.contains("HOME="), "{env}");
    }

    /// With `/dev/null` as stdin, `cat` would end at once.
    #[tokio::test]
    async fn stdin_is_a_pipe_the_host_holds_open() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("eof");
        let launch = Launch {
            entry: "e".to_owned(),
            program: script(
                dir.path(),
                &format!("/bin/cat > /dev/null; echo eof > {}", out.display()),
            ),
            env: Vec::new(),
        };
        let process = Os.launch(&launch).unwrap();

        tokio::time::sleep(Duration::from_millis(300)).await;

        assert!(
            !out.exists(),
            "stdin reads no end of file while the host holds it"
        );
        drop(process);
    }

    #[tokio::test]
    async fn terminate_reaches_the_process_and_its_children() {
        let dir = tempfile::tempdir().unwrap();
        let launch = Launch {
            entry: "e".to_owned(),
            program: script(dir.path(), "/bin/sleep 30 & wait"),
            env: Vec::new(),
        };
        let mut process = Os.launch(&launch).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        process.terminate();
        let status = tokio::time::timeout(Duration::from_secs(10), process.wait())
            .await
            .unwrap();

        assert!(status.contains("signal"), "{status}");
    }

    /// A killed orphan stays a zombie until PID 1 reaps it, which a container
    /// without an init process never does, so a zombie counts as stopped.
    fn running(pid: Pid) -> bool {
        if rustix::process::test_kill_process(pid).is_err() {
            return false;
        }
        #[cfg(target_os = "linux")]
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", pid.as_raw_nonzero()))
            && let Some((_, after_name)) = stat.rsplit_once(')')
            && after_name.trim_start().starts_with('Z')
        {
            return false;
        }
        true
    }

    #[tokio::test]
    async fn dropping_the_process_kills_children_that_outlive_it() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let launch = Launch {
            entry: "e".to_owned(),
            program: script(
                dir.path(),
                &format!("/bin/sleep 30 & echo $! > {}", pid_file.display()),
            ),
            env: Vec::new(),
        };
        let mut process = Os.launch(&launch).unwrap();
        let status = tokio::time::timeout(Duration::from_secs(10), process.wait())
            .await
            .unwrap();
        assert!(status.contains("exit status: 0"), "{status}");
        let child: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let child = Pid::from_raw(child).unwrap();
        assert!(running(child));

        drop(process);

        tokio::time::timeout(Duration::from_secs(5), async {
            while running(child) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the child that outlived the plugin is killed with its group");
    }

    #[tokio::test]
    async fn a_long_output_line_is_cut_and_marked() {
        let (mut writer, reader) = tokio::io::duplex(1024);
        let mut output = BufReader::new(reader);
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            writer.write_all(&[b'x'; 100]).await.unwrap();
            writer.write_all(b"\nnext\n").await.unwrap();
        });

        let mut line = Vec::new();
        (&mut output)
            .take(60)
            .read_until(b'\n', &mut line)
            .await
            .unwrap();
        assert_eq!(line.len(), 60);
        assert_eq!(skip_line(&mut output).await, 40);
        line.clear();
        output.read_until(b'\n', &mut line).await.unwrap();
        assert_eq!(line, b"next\n");
    }
}
