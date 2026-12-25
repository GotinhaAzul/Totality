//! Exercise the real CLI's shutdown before it can finish its startup logging.
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

const TIMEOUT: Duration = Duration::from_secs(20);

fn serve(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tot"));
    command
        .args([
            "--endpoint",
            "http://127.0.0.1:1",
            "--model",
            "test-model",
            "serve",
        ])
        .args(["--bind", "127.0.0.1:0", "--token-file"])
        .arg(root.join("token"))
        .current_dir(root)
        .env("TOT_CONFIG_DIR", root.join("config"))
        .env("TOT_DATA_DIR", root.join("data"))
        .env("TOT_SKIP_TOOL_PROBE", "1")
        .env_remove("TOT_API_KEY")
        .env_remove("LH_API_KEY")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    command
}

async fn ready(child: &mut Child, root: &Path) {
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout pipe"));
    let mut line = String::new();
    tokio::time::timeout(TIMEOUT, stdout.read_line(&mut line))
        .await
        .expect("server did not announce readiness")
        .expect("read readiness");
    let announcement: serde_json::Value = serde_json::from_str(&line).expect("readiness JSON");
    assert!(announcement["listening"].is_string(), "{announcement}");
    assert!(root.join("token").is_file());
}

async fn clean_stop(child: &mut Child, root: &Path) {
    let status = tokio::time::timeout(TIMEOUT, child.wait())
        .await
        .expect("server did not shut down")
        .expect("wait for server");
    assert!(status.success(), "server did not stop cleanly: {status}");
    assert!(!root.join("token").exists(), "server left its token behind");
}

#[cfg(unix)]
#[tokio::test]
async fn signals_are_listened_to_before_ready_is_printed() {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    use std::io::{ErrorKind, Write};
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use tokio::io::AsyncReadExt;

    for signal in [Signal::SIGTERM, Signal::SIGINT] {
        let dir = tempfile::tempdir().unwrap();
        let (reader, mut writer) = UnixStream::pair().unwrap();
        // Saturate stderr's transport. The child prints the readiness line,
        // then blocks on its next stderr write until we drain the socket. This
        // opens the previously racy window without a wall-clock sleep.
        writer.set_nonblocking(true).unwrap();
        for payload in [&[b'.'; 1024][..], b".".as_slice()] {
            loop {
                match writer.write(payload) {
                    Ok(n) => assert_ne!(n, 0),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) => panic!("prefill stderr: {e}"),
                }
            }
        }
        writer.set_nonblocking(false).unwrap();
        let mut child = serve(dir.path())
            .stderr(Stdio::from(OwnedFd::from(writer)))
            .spawn()
            .expect("start server");
        ready(&mut child, dir.path()).await;
        kill(Pid::from_raw(child.id().unwrap() as i32), signal).unwrap();

        // Let the child finish logging and enter the select loop only after
        // the signal has been sent to it, and continue draining on shutdown.
        reader.set_nonblocking(true).unwrap();
        let mut reader = tokio::net::UnixStream::from_std(reader).unwrap();
        let drain = tokio::spawn(async move {
            let _ = reader.read_to_end(&mut Vec::new()).await;
        });
        clean_stop(&mut child, dir.path()).await;
        drain.await.unwrap();
    }
}

#[cfg(windows)]
#[tokio::test]
async fn windows_console_ctrl_c_stops_the_server_cleanly() {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Console::{GenerateConsoleCtrlEvent, SetConsoleCtrlHandler};

    const HELPER: &str = "TOT_SERVE_SHUTDOWN_TEST_CONSOLE";
    const CTRL_C_EVENT: u32 = 0;
    const CREATE_NEW_CONSOLE: u32 = 0x10;

    if std::env::var_os(HELPER).is_none() {
        // A targeted Ctrl+C event isn't supported by Windows; group id 0
        // would broadcast to Cargo's console. Give this one helper its own
        // console, so the broadcast can never interrupt any unrelated test.
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "windows_console_ctrl_c_stops_the_server_cleanly",
                "--nocapture",
            ])
            .env(HELPER, "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command.as_std_mut().creation_flags(CREATE_NEW_CONSOLE);
        let output = tokio::time::timeout(TIMEOUT * 3, command.output())
            .await
            .expect("isolated console helper timed out")
            .expect("start console helper");
        assert!(
            output.status.success(),
            "console helper: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    // Clear any inherited CTRL+C-ignore flag, then handle Ctrl+C only in the
    // helper. A custom handler is not inherited by tot; it must register its
    // own. Unlike the other HTTP tests we do not convert a forced kill into
    // a successful assertion, even if the worker has no usable console.
    unsafe extern "system" fn ignore_ctrl_c(kind: u32) -> i32 {
        i32::from(kind == CTRL_C_EVENT)
    }
    assert_ne!(
        unsafe { SetConsoleCtrlHandler(None, 0) },
        0,
        "enable Ctrl+C"
    );
    assert_ne!(
        unsafe { SetConsoleCtrlHandler(Some(ignore_ctrl_c), 1) },
        0,
        "install test handler"
    );
    let dir = tempfile::tempdir().unwrap();
    let mut child = serve(dir.path()).stderr(Stdio::null()).spawn().unwrap();
    ready(&mut child, dir.path()).await;
    assert_ne!(
        unsafe { GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0) },
        0,
        "deliver Ctrl+C"
    );
    clean_stop(&mut child, dir.path()).await;
}
