//! Antigravity's `agy usage` subcommand, only in a live, signed-in chat.
//! No output from this process goes to the terminal or traffic log: a
//! client without a login prints a sign-in hint instead of a report.

use std::{
	path::Path,
	process::{Command, Stdio},
	time::{Duration, Instant},
};

use serde::Deserialize;
use stencil_acp::{
	ext::{QuotaMeter, QuotaPool, QuotaStatus},
	launch::Spec,
};
use stencil_thread::{Qos, Wake};
use tokio::io::AsyncReadExt as _;

const LIMIT: u64 = 256 * 1024;
const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(crate) struct Reader {
	pending: Option<flume::Receiver<Option<QuotaStatus>>>,
	last:    Option<Instant>,
	discard: bool,
}

impl Reader {
	pub(crate) fn start(&mut self, spec: &Spec, cwd: &Path, opened: bool, wake: Wake) {
		if self.pending.is_some()
			|| (!opened
				&& self
					.last
					.is_some_and(|t| t.elapsed() < Duration::from_mins(5)))
		{
			return;
		}
		let mut spec = spec.clone();
		spec.args.clear();
		let command = spec.command(cwd);
		let (tx, rx) = flume::bounded(1);
		self.pending = Some(rx);
		self.discard = false;
		stencil_os::io(Qos::Utility).spawn(async move {
			let _ = tx.send(run(command, TIMEOUT).await);
			wake.wake();
		});
	}

	pub(crate) fn discard(&mut self) {
		self.discard = true;
		self.last = None;
	}

	pub(crate) fn take(&mut self) -> Option<QuotaStatus> {
		let result = self.pending.as_ref()?.try_recv().ok()?;
		self.pending = None;
		if self.discard {
			return None;
		}
		let status = result?;
		self.last = Some(Instant::now());
		Some(status)
	}

	#[cfg(test)]
	pub(crate) const fn running(&self) -> bool {
		self.pending.is_some()
	}
}

/// The earliest version verified to answer `agy usage --json` without
/// probing the terminal. Older or unrecognized clients are never run.
pub fn supports(version: &str) -> bool {
	let mut parts = version.strip_prefix('v').unwrap_or(version).split('.');
	let mut number = || parts.next()?.parse::<u32>().ok();
	matches!((number(), number(), number()), (Some(a),Some(b),Some(c)) if (a,b,c) >= (1,6,1))
		&& parts.next().is_none()
}

async fn run(mut command: Command, timeout: Duration) -> Option<QuotaStatus> {
	command
		.args(["usage", "--json"])
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::null())
		.env("BROWSER", "false")
		.env_remove("DISPLAY")
		.env_remove("WAYLAND_DISPLAY");
	stencil_os::console::windowless(&mut command);
	#[cfg(unix)]
	stencil_os::process::in_new_session(&mut command);
	let mut child = tokio::process::Command::from(command)
		.kill_on_drop(true)
		.spawn()
		.ok()?;
	#[cfg(windows)]
	let _job = job(&child)?;
	let mut stdout = child.stdout.take()?.take(LIMIT + 1);
	let mut bytes = Vec::new();
	// Read to EOF before waiting. A descendant holding the pipe open must
	// not outlive the deadline, nor can the leader's pid be reused meanwhile.
	let read = async {
		if stdout.read_to_end(&mut bytes).await.ok()? > LIMIT as usize {
			return None;
		}
		child.wait().await.ok()
	};
	match tokio::time::timeout(timeout, read).await {
		Ok(Some(status)) if status.success() => parse(&bytes),
		Ok(Some(_)) => None,
		_ => {
			#[cfg(unix)]
			if let Some(pid) = child.id() {
				let _ = stencil_os::process::signal_group(pid, stencil_os::process::Signal::Kill);
			}
			#[cfg(windows)]
			drop(_job);
			let _ = child.kill().await;
			None
		},
	}
}

#[cfg(windows)]
fn job(child: &tokio::process::Child) -> Option<std::os::windows::io::OwnedHandle> {
	use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};

	use windows_sys::Win32::System::JobObjects::{
		AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
		JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
		SetInformationJobObject,
	};
	// SAFETY: unnamed job with default attributes.
	let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
	if handle.is_null() {
		return None;
	}
	// SAFETY: the fresh job handle belongs to this function.
	let job = unsafe { OwnedHandle::from_raw_handle(handle) };
	let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
	limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
	// SAFETY: both handles are open and limits matches the class and size.
	let joined = unsafe {
		SetInformationJobObject(
			job.as_raw_handle(),
			JobObjectExtendedLimitInformation,
			(&raw const limits).cast(),
			size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
		) != 0
			&& AssignProcessToJobObject(job.as_raw_handle(), child.raw_handle()?) != 0
	};
	joined.then_some(job)
}

#[derive(Deserialize)]
struct Output {
	status:  String,
	command: Usage,
}
#[derive(Deserialize)]
struct Usage {
	name: String,
	data: Data,
}
#[derive(Deserialize)]
struct Data {
	groups: Vec<Group>,
}
#[derive(Deserialize)]
struct Group {
	name:    String,
	#[serde(default)]
	buckets: Vec<Bucket>,
}
#[derive(Deserialize)]
struct Bucket {
	window:             String,
	/// Absent when agy has no measurement for this bucket.
	remaining_fraction: Option<f64>,
	reset_time:         Option<String>,
}

fn parse(bytes: &[u8]) -> Option<QuotaStatus> {
	let out: Output = serde_json::from_slice(bytes).ok()?;
	if out.status != "SUCCESS" || out.command.name != "usage" {
		return None;
	}
	let pools: Vec<_> = out
		.command
		.data
		.groups
		.into_iter()
		.filter_map(|group| {
			let meters: Vec<_> = group
				.buckets
				.into_iter()
				.filter_map(|b| {
					let left = b.remaining_fraction.filter(|f| (0.0..=1.0).contains(f))?;
					let window = match b.window.as_str() {
						"weekly" => Some("P7D".to_owned()),
						"5h" => Some("PT5H".to_owned()),
						_ => None,
					};
					Some(QuotaMeter {
						label: Some(b.window),
						window,
						used_percent: Some((1.0 - left) * 100.0),
						resets_at: b
							.reset_time
							.and_then(|s| s.parse::<jiff::Timestamp>().ok())
							.map(|t| t.as_second()),
						status: None,
					})
				})
				.collect();
			(!meters.is_empty()).then_some(QuotaPool { id: None, label: Some(group.name), meters })
		})
		.collect();
	(!pools.is_empty()).then_some(QuotaStatus { pools })
}

#[cfg(test)]
mod tests {
	use super::*;

	const OUTPUT: &str = r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Shared pool"},{"name":"Gemini Models","buckets":[{"window":"5h","remaining_fraction":0.75,"reset_time":"2035-01-15T14:00:00Z"},{"window":"unmeasured"},{"window":"weekly","remaining_fraction":1},{"window":"launch","remaining_fraction":0}]}]}}}"#;

	#[test]
	fn agy_quota_uses_only_successful_structured_buckets() {
		let status = parse(OUTPUT.as_bytes()).unwrap();
		let meters = &status.pools[0].meters;
		assert_eq!(meters[0].window.as_deref(), Some("PT5H"));
		assert_eq!(meters[0].used_percent, Some(25.));
		assert_eq!(
			meters[0].resets_at,
			Some(
				"2035-01-15T14:00:00Z"
					.parse::<jiff::Timestamp>()
					.unwrap()
					.as_second()
			)
		);
		assert_eq!(meters[1].window.as_deref(), Some("P7D"));
		assert_eq!(meters[1].used_percent, Some(0.));
		assert_eq!(meters[2].label.as_deref(), Some("launch"));
		assert_eq!(meters[2].used_percent, Some(100.));
		assert_eq!(parse(OUTPUT.replace("SUCCESS", "ERROR").as_bytes()), None);
		assert_eq!(parse(OUTPUT.replace("usage", "signin").as_bytes()), None);
		assert_eq!(parse(b"Sign in: https://example.invalid/login"), None);
	}

	#[cfg(unix)]
	#[test]
	fn agy_quota_is_single_flight_and_uses_the_chat_environment() {
		use std::os::unix::fs::PermissionsExt as _;
		let dir = tempfile::tempdir().unwrap();
		let program = dir.path().join("agy");
		std::fs::write(
			&program,
			format!(
				r#"#!/bin/sh
[ "$*" = 'usage --json' ] && [ "$BROWSER" = false ] && [ "$CHAT_CONTEXT" = active ] || exit 1
echo run >> calls
echo '{OUTPUT}'
"#
			),
		)
		.unwrap();
		std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
		let spec = Spec {
			program,
			args: vec!["acp".into()],
			env: vec![("CHAT_CONTEXT".into(), "active".into())],
		};
		let (tx, rx) = flume::unbounded();
		let mut reader = Reader::default();
		let wake = Wake::Channel(tx);
		reader.start(&spec, dir.path(), true, wake.clone());
		reader.start(&spec, dir.path(), true, wake.clone());
		rx.recv_timeout(Duration::from_secs(3)).unwrap();
		assert_eq!(reader.take(), parse(OUTPUT.as_bytes()));
		reader.start(&spec, dir.path(), false, wake);
		assert!(reader.pending.is_none());
		assert_eq!(std::fs::read_to_string(dir.path().join("calls")).unwrap(), "run\n");
	}

	#[cfg(unix)]
	#[tokio::test]
	async fn agy_quota_silently_refuses_login_nonzero_exit_and_oversize() {
		for script in [
			"echo 'Sign in: https://example.invalid/login'".to_owned(),
			format!("echo '{OUTPUT}'; exit 2"),
			format!("echo '{OUTPUT}'; printf '%300000s' ''"),
		] {
			let mut command = Command::new("/bin/sh");
			command.args(["-c", &script]);
			assert_eq!(run(command, TIMEOUT).await, None);
		}
	}

	#[cfg(unix)]
	#[tokio::test]
	async fn agy_quota_timeout_closes_child_pipes_too() {
		let dir = tempfile::tempdir().unwrap();
		let mut command = Command::new("/bin/sh");
		command
			.current_dir(dir.path())
			.args(["-c", "(sleep 5) & echo $! > child; wait"]);
		assert_eq!(run(command, Duration::from_millis(400)).await, None);
		let pid = std::fs::read_to_string(dir.path().join("child"))
			.unwrap()
			.trim()
			.parse::<u32>()
			.unwrap();
		assert!(stencil_os::process::exited_within(pid, Duration::from_secs(2)));
	}
}
