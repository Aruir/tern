//! A chat's `/fork`: asks the pane's daemon, over its JSON script protocol
//! (`crate::daemon::json`), to open a copy of this chat in a new pane
//! beside this one; the daemon starts it as `tern acp --fork <agent>:<session>`
//! from the session the chat announced.
//!
//! ```text
//! → {"hello":{}}
//! ← {"welcome":{"ops":["browser","fork"]}}
//! → {"id":1,"fork":{"block":3,"dir":"right","handoff":"…-41-0"}}
//! ← {"id":1,"fork":{"ok":{"block":13}}}
//! ```
//!
//! The chat's extra folders (`--add-dir`) can't ride on that command: each
//! fork leaves a [`Handoff`] in a file of its own under the cache's
//! `forks/`, names its token in the op, and the daemon starts the forked
//! chat with `--handoff TOKEN`, which takes
//! exactly that file as it starts ([`take`]); forks of one session that
//! start out of order each get their own. A handoff that can't be left
//! fails the fork before the daemon is asked; one that is gone by the time
//! the forked chat starts fails that chat. Files no fork took are removed
//! once [`HANDOFF_TTL`] old.
//!
//! A task handed to another agent ([`super::pane`]) travels the same way:
//! [`leave_task`] leaves it for the `tern acp <agent> --handoff TOKEN` opened
//! for it.

use std::{
	fs, io,
	path::{Path, PathBuf},
	sync::atomic::{AtomicU64, Ordering},
	time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use stencil_filetype::FileType;
use tern_acpchat::{ForkRequest, Handover, Image};

use crate::daemon::handoff_token;

/// What a daemon without the fork op says.
#[cfg(unix)]
const NO_FORK: &str = "This Tern can't fork panes";

/// How long a handoff waits for its fork (whose pane may first wait on a
/// slow login shell); an older one is left over from a fork that never
/// started.
const HANDOFF_TTL: Duration = Duration::from_hours(1);

/// The directory under the cache that holds handoffs.
const FORKS: &str = "forks";

/// What a fork, or a task's hand-over, leaves the chat it opens.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Handoff {
	/// The chat's extra folders.
	#[serde(default)]
	pub(super) dirs: Vec<PathBuf>,
	/// The task handed over; none for a fork.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(super) task: Option<Handover>,
}

/// Forks this pane's chat into a new pane to its right as `request` says,
/// handing it the request's folders under `cache`; the error is what to
/// tell the user.
pub(super) fn fork_pane(cache: &Path, request: &ForkRequest<'_>) -> Result<(), String> {
	let _span = tracing::debug_span!("acp_fork_pane", session = request.session).entered();
	let handoff = Handoff { dirs: request.add_dirs.to_vec(), task: None };
	let forks = cache.join(FORKS);
	hand_over(&handoff, |handoff| leave(&forks, handoff, SystemTime::now()), ask_daemon)
}

/// Leaves `handoff` with `leave` (unless there is nothing to hand over),
/// then asks the daemon with `ask` to fork, naming the entry's token; a
/// refused fork takes its entry back. A handoff `leave` can't write fails
/// the fork before the daemon is asked: the copy would quietly open
/// without the folders.
fn hand_over(
	handoff: &Handoff,
	leave: impl FnOnce(&Handoff) -> io::Result<PathBuf>,
	ask: impl FnOnce(Option<&str>) -> Result<(), String>,
) -> Result<(), String> {
	let entry = if *handoff == Handoff::default() {
		None
	} else {
		let entry = leave(handoff).map_err(|error| {
			tracing::warn!(error = %error, "cannot hand the fork over");
			stencil_i18n::tr!(
				"cli.acp_fork.can_t_hand_the_fork_over",
				error = stencil_i18n::Arg::display(&error),
			)
		})?;
		Some(entry)
	};
	let token = match &entry {
		None => None,
		Some(entry) => {
			let Some(token) = token_of(entry) else {
				remove(entry, "cannot remove a misnamed fork handoff");
				tracing::warn!(entry = %entry.display(), "fork handoff named no token");
				return Err(stencil_i18n::tr!("cli.acp_fork.handoff_file_has_no_name").into_owned());
			};
			Some(token)
		},
	};
	let forked = ask(token);
	if forked.is_err()
		&& let Some(entry) = &entry
	{
		remove(entry, "cannot remove the refused fork's handoff");
	}
	forked
}

/// Leaves `handoff` under `cache` for the chat `open` starts with its token;
/// what `open` returned. When that is an error, which is for the user, the
/// entry is taken back.
pub(super) fn leave_task<T>(
	cache: &Path,
	handoff: &Handoff,
	open: impl FnOnce(&str) -> Result<T, String>,
) -> Result<T, String> {
	let entry = leave(&cache.join(FORKS), handoff, SystemTime::now()).map_err(|error| {
		tracing::warn!(error = %error, "cannot leave the task");
		error.to_string()
	})?;
	token_of(&entry)
		.ok_or_else(|| stencil_i18n::tr!("cli.acp_fork.handoff_file_has_no_name").into_owned())
		.and_then(open)
		.inspect_err(|_| remove(&entry, "cannot remove the refused task"))
}

/// The token `entry` is taken by.
fn token_of(entry: &Path) -> Option<&str> {
	entry.file_stem()?.to_str().and_then(handoff_token)
}

/// Writes `images`, handed over with `token`, beside the handoffs under
/// `cache`, for a program that takes images as files; their paths. They go
/// with the expired handoffs. One that can't be written is left out.
pub(super) fn unpack(cache: &Path, token: &str, images: &[Image]) -> Vec<PathBuf> {
	let write = |(at, image): (usize, &Image)| {
		let kind = FileType::from_mime(&image.mime)?.extension()?;
		let path = cache.join(FORKS).join(format!("{token}-{at}.{kind}"));
		write_private(&path, &image.bytes()?)
			.inspect_err(|error| tracing::warn!(error = %error, "cannot unpack an image"))
			.ok()?;
		Some(path)
	};
	images.iter().enumerate().filter_map(write).collect()
}

/// Writes new file `path`, which only this user may read: it holds what was
/// said in a chat.
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
	let mut options = fs::OpenOptions::new();
	options.write(true).create_new(true);
	#[cfg(unix)]
	std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
	io::Write::write_all(&mut options.open(path)?, bytes)
}

/// Removes `path`, logging `why` when that fails.
fn remove(path: &Path, why: &str) {
	if let Err(error) = fs::remove_file(path) {
		tracing::debug!(error = %error, path = %path.display(), "{why}");
	}
}

/// Leaves `handoff` in `forks`, as left at `now`: written to a temporary
/// file, then renamed into place whole, after removing expired entries. The
/// entry is named `<unix nanos>-<pid>-<sequence>.json`, its stem the token
/// ([`handoff_token`]) the forked chat takes it by; its path.
fn leave(forks: &Path, handoff: &Handoff, now: SystemTime) -> io::Result<PathBuf> {
	/// Tells apart entries this process leaves in the same nanosecond.
	static SEQUENCE: AtomicU64 = AtomicU64::new(0);
	let nanos = now
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
		.as_nanos();
	let stem =
		format!("{nanos:024}-{}-{}", std::process::id(), SEQUENCE.fetch_add(1, Ordering::Relaxed));
	let json = serde_json::to_vec(handoff).map_err(io::Error::other)?;
	fs::create_dir_all(forks)?;
	sweep(forks, now);
	let temp = forks.join(format!("{stem}.tmp"));
	let entry = forks.join(format!("{stem}.json"));
	let written = write_private(&temp, &json).and_then(|()| fs::rename(&temp, &entry));
	if let Err(error) = written {
		let _ = fs::remove_file(&temp);
		return Err(error);
	}
	Ok(entry)
}

/// When the entry, temporary file or image `name` was left, read off its
/// name; `None` for a name [`leave`] and [`unpack`] don't write.
fn left_at(name: &str) -> Option<SystemTime> {
	let (stem, _) = name.rsplit_once('.')?;
	let (nanos, _) = stem.split_once('-')?;
	let nanos: u64 = nanos.parse().ok()?;
	Some(UNIX_EPOCH + Duration::from_nanos(nanos))
}

/// Removes the entries, temporary files and images in `forks` older than
/// [`HANDOFF_TTL`] at `now`: left by forks that never started, or read since.
fn sweep(forks: &Path, now: SystemTime) {
	let Ok(entries) = fs::read_dir(forks) else {
		return;
	};
	for entry in entries.filter_map(Result::ok) {
		let Some(at) = entry.file_name().to_str().and_then(left_at) else {
			continue;
		};
		// A clock that went back leaves entries "in the future": fresh.
		if now.duration_since(at).is_ok_and(|age| age > HANDOFF_TTL) {
			remove(&entry.path(), "cannot remove an expired fork handoff");
		}
	}
}

/// What the fork whose handoff is `token` handed over, taking that entry
/// from the cache `cache` away and removing expired ones; `None` when the
/// entry is gone or unreadable.
pub(super) fn take(cache: &Path, token: &str) -> Option<Handoff> {
	take_from(&cache.join(FORKS), token, SystemTime::now())
}

/// [`take`] from `forks` at `now`.
fn take_from(forks: &Path, token: &str, now: SystemTime) -> Option<Handoff> {
	let taken = handoff_token(token).and_then(|token| {
		let path = forks.join(format!("{token}.json"));
		let json = fs::read(&path)
			.inspect_err(|error| tracing::warn!(error = %error, token, "no fork handoff"))
			.ok()?;
		remove(&path, "cannot remove a taken fork handoff");
		serde_json::from_slice(&json)
			.inspect_err(|error| tracing::warn!(error = %error, token, "unreadable fork handoff"))
			.ok()
	});
	sweep(forks, now);
	taken
}

/// Asks the pane's daemon to fork this pane's chat into a new pane to its
/// right, the new chat taking handoff `token`; the error is what to tell
/// the user.
#[cfg(unix)]
fn ask_daemon(token: Option<&str>) -> Result<(), String> {
	use crate::daemon::identity::{PANE_ENV, PANE_SOCKET_ENV};
	let socket = std::env::var_os(PANE_SOCKET_ENV)
		.filter(|socket| !socket.is_empty())
		.ok_or_else(|| stencil_i18n::tr!("cli.acp_fork.outside_tern_pane").into_owned())?;
	let block = std::env::var(PANE_ENV)
		.ok()
		.and_then(|pane| pane.parse().ok())
		.ok_or_else(|| stencil_i18n::tr!("cli.acp_fork.outside_tern_pane").into_owned())?;
	unix::fork(Path::new(&socket), block, token)
}

/// Forking needs the daemon's Unix socket.
#[cfg(not(unix))]
fn ask_daemon(_token: Option<&str>) -> Result<(), String> {
	Err(stencil_i18n::tr!("cli.acp_fork.fork_needs_mac_or_linux").into_owned())
}

#[cfg(test)]
mod tests {
	use std::cell::Cell;

	use super::*;

	fn handoff(dirs: &[&str]) -> Handoff {
		Handoff { dirs: dirs.iter().map(PathBuf::from).collect(), task: None }
	}

	/// The token `entry` is taken by.
	fn token(entry: &Path) -> &str {
		token_of(entry).expect("named")
	}

	/// A task with a one-byte PNG (`AQ==`).
	fn task() -> Handoff {
		Handoff {
			dirs: vec![PathBuf::from("/srv/lib")],
			task: Some(Handover {
				from:   "Claude Code".into(),
				block:  3,
				task:   "fix it".into(),
				recap:  Some("said".into()),
				images: vec![Image { mime: "image/png".into(), data: "AQ==".into() }],
				files:  vec![PathBuf::from("/srv/lib/report.pdf")],
			}),
		}
	}

	#[test]
	fn a_task_reaches_the_chat_opened_for_it_and_a_refused_one_is_taken_back() {
		let cache = tempfile::tempdir().expect("temp dir");
		let taken = leave_task(cache.path(), &task(), |token| {
			#[cfg(unix)]
			{
				use std::os::unix::fs::PermissionsExt as _;
				let entry = cache.path().join(FORKS).join(format!("{token}.json"));
				let mode = fs::metadata(entry).expect("left").permissions().mode();
				assert_eq!(mode & 0o777, 0o600);
			}
			Ok(take(cache.path(), token))
		});
		assert_eq!(taken, Ok(Some(task())));
		let mut named = String::new();
		let refused: Result<(), _> = leave_task(cache.path(), &task(), |token| {
			token.clone_into(&mut named);
			Err("no room".to_owned())
		});
		assert_eq!(refused, Err("no room".to_owned()));
		assert_eq!(take(cache.path(), &named), None);
	}

	#[test]
	fn a_tasks_images_unpack_beside_it_and_expire_with_it() {
		let cache = tempfile::tempdir().expect("temp dir");
		let forks = cache.path().join(FORKS);
		let now = SystemTime::now();
		let entry = leave(&forks, &task(), now).expect("leave");
		let images = task().task.expect("a task").images;
		let files = unpack(cache.path(), token(&entry), &images);
		let [file] = &files[..] else {
			panic!("one image: {files:?}");
		};
		assert_eq!(file.extension().and_then(|kind| kind.to_str()), Some("png"));
		assert_eq!(fs::read(file).expect("the image"), [1]);
		sweep(&forks, now);
		assert!(file.exists());
		sweep(&forks, now + HANDOFF_TTL + Duration::from_secs(1));
		assert!(!file.exists() && !entry.exists());
	}

	#[test]
	fn each_fork_takes_its_own_handoff_whatever_order_they_start_in() {
		let cache = tempfile::tempdir().expect("temp dir");
		let forks = cache.path().join(FORKS);
		let now = SystemTime::now();
		let first = handoff(&["/srv/lib"]);
		let second = handoff(&["/srv/app"]);
		let one = leave(&forks, &first, now).expect("leave");
		let two = leave(&forks, &second, now + Duration::from_millis(1)).expect("leave");
		assert!(handoff_token(token(&one)).is_some() && token(&one) != token(&two));
		// The second fork's chat starts first.
		assert_eq!(take(cache.path(), token(&two)), Some(second));
		assert_eq!(take(cache.path(), token(&one)), Some(first));
		// Each is gone once taken; a token naming no file, or no valid
		// token, hands nothing over.
		assert_eq!(take(cache.path(), token(&one)), None);
		assert_eq!(take(cache.path(), "../escape"), None);
	}

	#[test]
	fn the_daemon_hears_the_token_and_a_refused_fork_takes_back_only_its_own_entry() {
		let cache = tempfile::tempdir().expect("temp dir");
		let forks = cache.path().join(FORKS);
		let waiting = leave(&forks, &handoff(&["/a"]), SystemTime::now()).expect("leave");
		let asked = std::cell::RefCell::new(None);
		let refused = hand_over(
			&handoff(&["/b"]),
			|handoff| leave(&forks, handoff, SystemTime::now()),
			|token| {
				*asked.borrow_mut() = token.map(str::to_owned);
				Err("Block 3 runs no chat".to_owned())
			},
		);
		assert_eq!(refused, Err("Block 3 runs no chat".to_owned()));
		let asked = asked.into_inner().expect("the daemon heard a token");
		assert!(!forks.join(format!("{asked}.json")).exists(), "taken back");
		assert!(waiting.exists());
		// Nothing to hand over leaves nothing and names no token.
		let mut named = Some("unset".to_owned());
		let forked = hand_over(
			&Handoff::default(),
			|_| panic!("nothing to leave"),
			|token| {
				named = token.map(str::to_owned);
				Ok(())
			},
		);
		assert_eq!((forked, named), (Ok(()), None));
	}

	#[test]
	fn a_handoff_that_cannot_be_left_fails_the_fork_before_the_daemon_is_asked() {
		let asked = Cell::new(false);
		let ask = |_: Option<&str>| {
			asked.set(true);
			Ok(())
		};
		let unwritable = |_: &Handoff| Err(io::Error::from(io::ErrorKind::StorageFull));
		let forked = hand_over(&handoff(&["/srv/lib"]), unwritable, ask);
		assert!(forked.is_err_and(|error| error.starts_with("Can't hand the fork over")));
		assert!(!asked.get());
		// A cache that is no directory can't take one either.
		let file = tempfile::NamedTempFile::new().expect("temp file");
		let forks = file.path().join(FORKS);
		let forked = hand_over(
			&handoff(&["/srv/lib"]),
			|handoff| leave(&forks, handoff, SystemTime::now()),
			ask,
		);
		assert!(forked.is_err());
		assert!(!asked.get());
	}

	#[test]
	fn expired_handoffs_are_cleaned() {
		let cache = tempfile::tempdir().expect("temp dir");
		let forks = cache.path().join(FORKS);
		let now = SystemTime::now();
		let stale = now - HANDOFF_TTL - Duration::from_secs(1);
		let old = leave(&forks, &handoff(&["/old"]), stale).expect("leave");
		let crashed = old.with_extension("tmp");
		fs::write(&crashed, b"{").expect("half-written");
		let fresh = handoff(&["/new"]);
		let entry = leave(&forks, &fresh, now).expect("leave");
		assert!(!old.exists() && !crashed.exists());
		assert_eq!(take_from(&forks, token(&entry), now), Some(fresh));
		assert_eq!(take_from(&forks, token(&entry), now), None);
	}
}

#[cfg(unix)]
mod unix {
	use std::{
		io,
		os::unix::net::UnixStream,
		path::Path,
		time::{Duration, Instant},
	};

	use serde_json::{Value, json};

	use super::NO_FORK;
	use crate::daemon::wire::{frame, read_frame, write_frame};

	/// How long the daemon has to welcome the hello.
	const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
	/// How long the daemon has to answer the fork.
	const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

	/// Asks the daemon at `socket` to fork block `block` to its right, the
	/// new chat taking handoff `token`.
	pub(super) fn fork(socket: &Path, block: u64, token: Option<&str>) -> Result<(), String> {
		let _span = tracing::debug_span!("acp_fork", block).entered();
		let deadline = Instant::now() + CONNECT_TIMEOUT;
		let mut stream = UnixStream::connect(socket).map_err(|error| {
			stencil_i18n::tr!(
				"cli.acp_fork.can_t_reach_tern",
				error = stencil_i18n::Arg::display(&error),
			)
		})?;
		stream
			.set_write_timeout(Some(CONNECT_TIMEOUT))
			.map_err(|error| {
				stencil_i18n::tr!(
					"cli.acp_fork.can_t_reach_tern",
					error = stencil_i18n::Arg::display(&error),
				)
			})?;
		send(&mut stream, &json!({ "hello": {} })).map_err(|error| {
			stencil_i18n::tr!(
				"cli.acp_fork.can_t_reach_tern_2",
				value_1 = stencil_i18n::Arg::display(&(describe(&error))),
			)
		})?;
		let ops = loop {
			let reply = receive(&mut stream, deadline).map_err(|error| {
				// A daemon from before the JSON protocol hangs up on the hello.
				if error.kind() == io::ErrorKind::UnexpectedEof {
					NO_FORK.to_owned()
				} else {
					stencil_i18n::tr!(
						"cli.acp_fork.tern_didn_t_answer",
						value_1 = stencil_i18n::Arg::display(&(describe(&error))),
					)
				}
			})?;
			if let Some(welcome) = reply.get("welcome") {
				break welcome.get("ops").cloned().unwrap_or_default();
			}
		};
		if !ops
			.as_array()
			.is_some_and(|ops| ops.iter().any(|op| op == "fork"))
		{
			return Err(NO_FORK.to_owned());
		}
		let mut op = json!({ "block": block, "dir": "right" });
		if let Some(token) = token {
			op["handoff"] = token.into();
		}
		send(&mut stream, &json!({ "id": 1, "fork": op })).map_err(|error| {
			stencil_i18n::tr!(
				"cli.acp_fork.can_t_reach_tern_2",
				value_1 = stencil_i18n::Arg::display(&(describe(&error))),
			)
		})?;
		let deadline = Instant::now() + ANSWER_TIMEOUT;
		loop {
			let reply = receive(&mut stream, deadline).map_err(|error| {
				stencil_i18n::tr!(
					"cli.acp_fork.tern_didn_t_answer_the_fork",
					value_1 = stencil_i18n::Arg::display(&(describe(&error))),
				)
			})?;
			let Some(answer) = reply
				.get("fork")
				.filter(|_| reply.get("id").and_then(Value::as_u64) == Some(1))
			else {
				continue;
			};
			if answer.get("ok").is_some() {
				tracing::info!(block, "chat forked");
				return Ok(());
			}
			let error = answer.get("error");
			let text = |key: &str| {
				error
					.and_then(|error| error.get(key))
					.and_then(Value::as_str)
			};
			let message = text("message").or_else(|| text("kind")).map_or_else(
				|| stencil_i18n::tr!("cli.acp_fork.fork_rejected"),
				std::borrow::Cow::Borrowed,
			);
			tracing::warn!(block, %message, "fork refused");
			return Err(message.into_owned());
		}
	}

	/// Sends `message` as one frame.
	fn send(stream: &mut UnixStream, message: &Value) -> io::Result<()> {
		write_frame(stream, &frame(message.to_string().as_bytes())?)
	}

	/// The next frame's JSON object, read by `deadline`.
	fn receive(stream: &mut UnixStream, deadline: Instant) -> io::Result<Value> {
		let left = deadline.saturating_duration_since(Instant::now());
		if left.is_zero() {
			return Err(io::ErrorKind::TimedOut.into());
		}
		// macOS refuses the option once the daemon has hung up; the read
		// then finds what it left, or the end, without waiting.
		if let Err(error) = stream.set_read_timeout(Some(left)) {
			tracing::debug!(error = %error, "cannot set the fork's read timeout");
		}
		let payload = read_frame(stream)?;
		let value: Value = serde_json::from_slice(&payload)
			.map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
		if !value.is_object() {
			return Err(io::Error::new(
				io::ErrorKind::InvalidData,
				stencil_i18n::tr!("cli.acp_fork.not_a_json_object").into_owned(),
			));
		}
		Ok(value)
	}

	/// `error` for the user: a read timeout says so.
	fn describe(error: &io::Error) -> String {
		match error.kind() {
			io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => "timed out".to_owned(),
			io::ErrorKind::UnexpectedEof => "it closed the connection".to_owned(),
			_ => error.to_string(),
		}
	}

	#[cfg(test)]
	mod tests {
		use std::os::unix::net::UnixListener;

		use super::*;

		#[test]
		fn a_fork_needs_the_op_and_reports_the_daemons_answer() {
			let ok = r#"{"id":1,"fork":{"ok":{"block":13}}}"#;
			let refused =
				r#"{"id":1,"fork":{"error":{"kind":"not_agent","message":"Block 3 runs no chat"}}}"#;
			let cases: [(&str, Option<&str>, Result<(), String>); 4] = [
				(r#"{"welcome":{"ops":["browser"]}}"#, None, Err(NO_FORK.to_owned())),
				(r#"{"welcome":{}}"#, None, Err(NO_FORK.to_owned())),
				(r#"{"welcome":{"ops":["browser","fork"]}}"#, Some(ok), Ok(())),
				(
					r#"{"welcome":{"ops":["browser","fork"]}}"#,
					Some(refused),
					Err("Block 3 runs no chat".to_owned()),
				),
			];
			for (welcome, answer, want) in cases {
				let dir = tempfile::tempdir().expect("temp dir");
				let socket = dir.path().join("daemon.sock");
				let listener = UnixListener::bind(&socket).expect("bind");
				let daemon = stencil_thread::Builder::new("fake-daemon", stencil_thread::Qos::User)
					.spawn(move || {
						let (mut stream, _) = listener.accept().expect("accept");
						let hello = read_frame(&mut stream).expect("hello");
						assert_eq!(
							serde_json::from_slice::<Value>(&hello).ok(),
							Some(json!({ "hello": {} }))
						);
						// An answer to someone else's op first: skipped.
						let other = br#"{"id":7,"browser":{"ok":{}}}"#;
						write_frame(&mut stream, &frame(other).expect("frame")).expect("other");
						write_frame(&mut stream, &frame(welcome.as_bytes()).expect("frame"))
							.expect("welcome");
						let answer = answer?;
						let op = read_frame(&mut stream).expect("fork op");
						write_frame(&mut stream, &frame(answer.as_bytes()).expect("frame"))
							.expect("answer");
						serde_json::from_slice::<Value>(&op).ok()
					})
					.expect("spawn");
				assert_eq!(fork(&socket, 3, None), want, "{welcome} {answer:?}");
				let op = daemon.join().expect("daemon");
				if answer.is_some() {
					assert_eq!(op, Some(json!({ "id": 1, "fork": { "block": 3, "dir": "right" } })));
				}
			}
		}

		#[test]
		fn a_fork_names_its_handoff() {
			let dir = tempfile::tempdir().expect("temp dir");
			let socket = dir.path().join("daemon.sock");
			let listener = UnixListener::bind(&socket).expect("bind");
			let daemon = stencil_thread::Builder::new("fake-daemon", stencil_thread::Qos::User)
				.spawn(move || {
					let (mut stream, _) = listener.accept().expect("accept");
					read_frame(&mut stream).expect("hello");
					let welcome = br#"{"welcome":{"ops":["fork"]}}"#;
					write_frame(&mut stream, &frame(welcome).expect("frame")).expect("welcome");
					let op = read_frame(&mut stream).expect("fork op");
					let ok = br#"{"id":1,"fork":{"ok":{"block":13}}}"#;
					write_frame(&mut stream, &frame(ok).expect("frame")).expect("answer");
					serde_json::from_slice::<Value>(&op).ok()
				})
				.expect("spawn");
			assert_eq!(fork(&socket, 3, Some("12-3-0")), Ok(()));
			assert_eq!(
				daemon.join().expect("daemon"),
				Some(json!({ "id": 1, "fork": { "block": 3, "dir": "right", "handoff": "12-3-0" } }))
			);
		}
	}
}
