//! Handing a task to another agent: a draft that starts with `@agent`
//! opens that agent in a block beside the chat, starting with the rest of
//! the draft and a recap of the conversation
//! ([`Transcript::recap`](crate::transcript::Transcript::recap)).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use stencil_encoding::base64::{Engine as _, STANDARD};

use crate::{Launch, Target};

/// omp's id in a draft (`@omp`) and on `tern acp`'s command line.
pub const OMP: &str = "omp";

/// A task as the chat it was handed to gets it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Handover {
	/// The agent whose chat handed it over, by name.
	pub from:   String,
	/// The block that chat runs in.
	pub block:  u64,
	/// What to do: the new chat's first prompt.
	pub task:   String,
	/// The conversation the task comes from, for the model only; `None` when
	/// nothing was said yet.
	pub recap:  Option<String>,
	/// The images attached to the draft.
	pub images: Vec<Image>,
	/// The paths of attached audio, video and PDF files on this host.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub files:  Vec<PathBuf>,
}

/// An image that goes with a [`Handover`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
	/// Its MIME type (`image/png`).
	pub mime: String,
	/// The encoded image, in base64.
	pub data: String,
}

impl Image {
	/// Encodes an attached image for the other chat.
	pub fn new(mime: &str, data: &[u8]) -> Self {
		Self { mime: mime.to_owned(), data: STANDARD.encode(data) }
	}

	/// The encoded image's bytes; `None` when [`Self::data`] is no base64.
	pub fn bytes(&self) -> Option<Vec<u8>> {
		STANDARD
			.decode(&self.data)
			.inspect_err(|error| tracing::warn!(%error, "a handed-over image is unreadable"))
			.ok()
	}
}

/// What a chat asks its [`Pane`](crate::Pane) to open for a task.
pub struct HandoverRequest<'a> {
	/// The agent that takes it.
	pub to:       &'a Target,
	/// The folder the chat works in, which the new one gets too.
	pub cwd:      &'a Path,
	/// The chat's additional directories, which the new one gets too.
	pub add_dirs: &'a [PathBuf],
	/// The task.
	pub handover: Handover,
}

/// An agent a chat can hand a task to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer<'a> {
	/// What opens.
	pub to:   Target,
	/// What names it after the `@`.
	pub id:   &'a str,
	/// Its name.
	pub name: &'a str,
}

impl Peer<'_> {
	/// Whether typing `query` after the `@` offers it: its id, or a word of
	/// its name, starts so.
	pub fn matches(&self, query: &str) -> bool {
		let starts = |text: &str| {
			text
				.get(..query.len())
				.is_some_and(|head| head.eq_ignore_ascii_case(query))
		};
		starts(self.id) || self.name.split_whitespace().any(starts)
	}
}

/// The agents `launch`'s chat can hand a task to: every other available one,
/// and omp when it was found; none outside a Tern pane.
pub fn peers(launch: &Launch) -> Vec<Peer<'_>> {
	if launch.pane.is_none() {
		return Vec::new();
	}
	let mut peers: Vec<Peer<'_>> = launch
		.agents
		.iter()
		.filter(|agent| agent.id != launch.agent.id)
		.map(|agent| Peer {
			to:   Target::Agent(agent.id.clone()),
			id:   &agent.id,
			name: &agent.name,
		})
		.collect();
	// A custom agent may go by omp's id: `tern acp omp` is that one then.
	if launch.omp && launch.agents.iter().all(|agent| agent.id != OMP) {
		peers.insert(0, Peer { to: Target::Omp, id: OMP, name: OMP });
	}
	peers
}

/// The one of `peers` draft `text` starts by naming (`@id`, then whitespace
/// or the end), and the task after it. `@id/` and any `@` further in are file
/// mentions.
pub fn addressed<'a, 'p>(text: &'a str, peers: &'p [Peer<'p>]) -> Option<(&'p Peer<'p>, &'a str)> {
	let rest = text.trim_start().strip_prefix('@')?;
	let (id, task) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
	let peer = peers.iter().find(|peer| peer.id.eq_ignore_ascii_case(id))?;
	Some((peer, task.trim()))
}
