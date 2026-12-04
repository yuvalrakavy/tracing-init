//! A watchdog that samples the stacks of a test process which outlives a set age.
//!
//! nextest ends a hung test by signalling its whole process group, test binary included, so a
//! sample taken on that signal is too late. The wrapper therefore samples once, at an age the
//! driver chooses before nextest's terminate, and keeps the result in a file beside the run's
//! journal. A sampler that is missing or fails leaves its reason in the file; it never changes the
//! test's verdict.

use serde_json::{json, Value};
use std::{
    env,
    fmt::Write as _,
    io::Write as _,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::process::Command;

/// Bound on one sampler run, symbolication included. The driver's margin before the terminate
/// must exceed it.
const SAMPLER_BOUND: Duration = Duration::from_secs(120);
/// Seconds macOS `sample` watches the process. A parked thread shows in every sample.
const SAMPLE_SECONDS: &str = "2";

pub struct Watch {
    pub after: Duration,
    dir: PathBuf,
}

impl Watch {
    /// `STORE_TEST_LOG_STACKS_AFTER_MS` (unset or 0: no watchdog) and `STORE_TEST_LOG_STACKS_DIR`
    /// (default `stacks/` beside `STORE_TEST_LOG_EVENTS_PATH`; neither: no watchdog).
    pub fn from_env() -> Option<Self> {
        let after = env::var("STORE_TEST_LOG_STACKS_AFTER_MS")
            .ok()?
            .parse::<u64>()
            .ok()
            .filter(|ms| *ms > 0)?;
        let dir = env::var_os("STORE_TEST_LOG_STACKS_DIR")
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                let journal = PathBuf::from(env::var_os("STORE_TEST_LOG_EVENTS_PATH")?);
                Some(journal.parent()?.join("stacks"))
            })?;
        Some(Self {
            after: Duration::from_millis(after),
            dir,
        })
    }

    /// Samples `pid` once and writes `<dir>/<name>-<execution id>.txt`. Returns
    /// `{path, sampler, status}` for the end event.
    pub async fn sample(&self, name: &str, execution_id: &str, pid: u32, age: Duration) -> Value {
        let path = self
            .dir
            .join(format!("{}-{execution_id}.txt", path_safe(name)));
        let started = Instant::now();
        let (sampler, status, body) = run_sampler(pid, &path).await;
        let mut text = String::new();
        let _ = writeln!(
            text,
            "test: {name}\nexecution_id: {execution_id}\npid: {pid}"
        );
        let _ = writeln!(text, "age_at_sample_ms: {}", age.as_millis());
        let _ = writeln!(text, "sampler: {sampler}\nstatus: {status}");
        let _ = writeln!(text, "sampler_ms: {}\n", started.elapsed().as_millis());
        text.push_str(&body);
        let proc = proc_waits(pid);
        if !proc.is_empty() {
            text.push_str("\n--- /proc wait channels ---\n");
            text.push_str(&proc);
        }
        let status =
            match std::fs::create_dir_all(&self.dir).and_then(|_| std::fs::write(&path, text)) {
                Ok(()) => status,
                Err(e) => format!("not written: {e}"),
            };
        // A closed stderr must not panic the wrapper (eprintln would).
        let _ = writeln!(
            std::io::stderr(),
            "logmon-nextest-wrapper: stacks of {name} (pid {pid}) at {} ms: {} ({status})",
            age.as_millis(),
            path.display()
        );
        json!({"path": path.to_string_lossy(), "sampler": sampler, "status": status})
    }
}

/// The first sampler on PATH: macOS `sample`, then Linux `eu-stack`, then `gdb`.
async fn run_sampler(pid: u32, path: &Path) -> (String, String, String) {
    let pid_s = pid.to_string();
    let part = path.with_extension("part");
    let candidates: [(&str, Vec<String>); 3] = [
        (
            "sample",
            vec![
                pid_s.clone(),
                SAMPLE_SECONDS.into(),
                "-file".into(),
                part.to_string_lossy().into_owned(),
            ],
        ),
        ("eu-stack", vec!["-p".into(), pid_s.clone()]),
        (
            "gdb",
            vec![
                "-p".into(),
                pid_s,
                "-batch".into(),
                "-ex".into(),
                "thread apply all bt".into(),
            ],
        ),
    ];
    let Some((exe, args)) = candidates
        .into_iter()
        .find_map(|(name, args)| on_path(name).map(|exe| (exe, args)))
    else {
        return (
            "none".into(),
            "no sampler".into(),
            "No stack sampler found on PATH (sample, eu-stack, gdb).\n".into(),
        );
    };
    if let Some(dir) = part.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let shown = format!("{} {}", exe.display(), args.join(" "));
    let mut cmd = Command::new(&exe);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let outcome = tokio::time::timeout(SAMPLER_BOUND, cmd.output()).await;
    let mut body = std::fs::read_to_string(&part).unwrap_or_default();
    let _ = std::fs::remove_file(&part);
    let status = match outcome {
        Err(_) => format!("timeout after {} s", SAMPLER_BOUND.as_secs()),
        Ok(Err(e)) => format!("error: {e}"),
        Ok(Ok(out)) => {
            body.push_str(&String::from_utf8_lossy(&out.stdout));
            if !out.stderr.is_empty() {
                body.push_str("\n--- sampler stderr ---\n");
                body.push_str(&String::from_utf8_lossy(&out.stderr));
            }
            if out.status.success() {
                "ok".into()
            } else {
                format!("sampler failed: {}", out.status)
            }
        }
    };
    (shown, status, body)
}

fn on_path(name: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|p| {
            use std::os::unix::fs::PermissionsExt;
            p.metadata()
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        })
}

/// Linux: each thread's name, state and kernel wait channel, readable as the same user even when
/// ptrace is refused. Empty elsewhere.
fn proc_waits(pid: u32) -> String {
    let mut out = String::new();
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return out;
    };
    for task in tasks.flatten() {
        let read = |f: &str| {
            std::fs::read_to_string(task.path().join(f))
                .map(|s| s.trim().to_string())
                .unwrap_or_default()
        };
        let state = read("stat")
            .rsplit_once(") ")
            .map(|(_, rest)| rest.chars().next().unwrap_or('?'))
            .unwrap_or('?');
        let _ = writeln!(
            out,
            "tid {} comm {} state {} wchan {}",
            task.file_name().to_string_lossy(),
            read("comm"),
            state,
            read("wchan")
        );
    }
    out
}

fn path_safe(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .take(150)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::path_safe;

    #[test]
    fn a_test_name_becomes_one_path_component() {
        assert_eq!(
            path_safe("rust:store_server::bin/store_server::a::b"),
            "rust_store_server__bin_store_server__a__b"
        );
        assert_eq!(path_safe(&"x".repeat(400)).len(), 150);
    }
}
