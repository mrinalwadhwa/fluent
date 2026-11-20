//! Run independent Tester shells inside one owned execution tree.
//!
//! The anonymous input and capture files have no candidate-writable names.
//! Only the supervisor writes its protocol pipe; shells receive their own
//! stdout/stderr files and never inherit the protocol's stdout or stdin.
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Instant;

#[derive(Serialize, Deserialize)]
pub(crate) struct Request {
    pub workspace: PathBuf,
    pub profile: Option<PathBuf>,
    pub commands: Vec<CommandRequest>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct CommandRequest {
    pub index: usize,
    pub command: String,
    pub settlement: Option<PathBuf>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CommandOutput {
    pub index: usize,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub error: Option<String>,
}

fn run(
    request: CommandRequest,
    workspace: &std::path::Path,
    profile: Option<&std::path::Path>,
) -> CommandOutput {
    let start = Instant::now();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let result = (|| -> Result<i32> {
        // Files allow the shell to exit even if a leaked descendant retains its
        // output descriptors. The host's per-command inventory detects that leak.
        let capture_directory = request.settlement.as_deref().unwrap_or(workspace);
        let mut out = tempfile::tempfile_in(capture_directory)?;
        let mut err = tempfile::tempfile_in(capture_directory)?;
        let mut command = match profile {
            Some(path) => {
                let mut command = Command::new("/usr/bin/sandbox-exec");
                command.arg("-f").arg(path).arg("sh");
                command
            }
            None => Command::new("sh"),
        };
        command
            .arg("-c")
            .arg(&request.command)
            .current_dir(workspace)
            .stdin(Stdio::null())
            .stdout(out.try_clone()?)
            .stderr(err.try_clone()?);
        if let Some(directory) = &request.settlement {
            command
                .env("TMPDIR", directory)
                .env("FLUENT_RELEASE_TEST_ROOTS", directory);
        }
        let status = command.status().context("launch parallel Tester shell")?;
        // Bound reads to the bytes present at settlement; a leaked writer cannot
        // keep capture alive by continually extending its output file.
        let out_len = out.metadata()?.len();
        let err_len = err.metadata()?.len();
        out.seek(SeekFrom::Start(0))?;
        err.seek(SeekFrom::Start(0))?;
        out.take(out_len).read_to_end(&mut stdout)?;
        err.take(err_len).read_to_end(&mut stderr)?;
        Ok(status.code().unwrap_or(-1))
    })();
    let (exit_code, error) = match result {
        Ok(code) => (code, None),
        Err(error) => (-1, Some(format!("{error:#}"))),
    };
    CommandOutput {
        index: request.index,
        exit_code,
        duration_ms: start.elapsed().as_millis() as u64,
        stdout,
        stderr,
        error,
    }
}

/// Execute the private supervisor protocol, without invoking Work or providers.
#[doc(hidden)]
pub fn serve() -> Result<()> {
    let request: Request = serde_json::from_reader(std::io::stdin().lock())?;
    let workspace = &request.workspace;
    let profile = request.profile.as_deref();
    std::thread::scope(|scope| -> Result<()> {
        // Join every command before returning, including on launch failure.
        let handles = request
            .commands
            .into_iter()
            .map(|command| {
                scope.spawn(move || {
                    let output = run(command, workspace, profile);
                    let mut pipe = std::io::stdout().lock();
                    serde_json::to_writer(&mut pipe, &output)?;
                    pipe.write_all(b"\n")?;
                    pipe.flush()?;
                    Ok::<_, anyhow::Error>(())
                })
            })
            .collect::<Vec<_>>();
        let mut failure = None;
        for handle in handles {
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => failure = Some(error),
                Err(_) => failure = Some(anyhow::anyhow!("Tester supervisor thread panicked")),
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(())
    })
}
