//! The Tern pane a `tern acp` chat runs in ([`tern_acpchat::Pane`]): its
//! `/fork` ([`fork`]), the block it opens for a task handed to another agent
//! (`tern acp <agent> --handoff TOKEN`, split beside this one as `tern split`
//! would) and the blocks it shows.

use std::path::PathBuf;

use tern_acpchat::{ForkRequest, HandoverRequest, OMP, Target};

use super::fork::{self, Handoff};
use crate::{
	daemon::{
		identity::{PANE_ENV, PANE_SOCKET_ENV},
		script::{Launch, Script},
	},
	layout::Axis,
};

/// The daemon pane this process runs in.
pub(super) struct Pane {
	/// Its id.
	block:  u64,
	/// The socket of the daemon that runs it.
	socket: PathBuf,
	/// The cache that holds handoffs.
	cache:  PathBuf,
}

impl Pane {
	/// The pane the environment names; `None` outside one. Handoffs go under
	/// `cache`.
	pub(super) fn here(cache: PathBuf) -> Option<Self> {
		let block = std::env::var(PANE_ENV).ok()?.parse().ok()?;
		let socket = std::env::var_os(PANE_SOCKET_ENV).filter(|socket| !socket.is_empty())?;
		Some(Self { block, socket: socket.into(), cache })
	}
}

impl tern_acpchat::Pane for Pane {
	fn block(&self) -> u64 {
		self.block
	}

	fn fork(&self, request: &ForkRequest<'_>) -> Result<(), String> {
		fork::fork_pane(&self.cache, request)
	}

	fn hand_over(&self, request: &HandoverRequest<'_>) -> Result<u64, String> {
		let _span = tracing::debug_span!("acp_hand_over", to = ?request.to).entered();
		let agent = match request.to {
			Target::Agent(id) => id.as_str(),
			Target::Omp => OMP,
		};
		let handoff =
			Handoff { dirs: request.add_dirs.to_vec(), task: Some(request.handover.clone()) };
		fork::leave_task(&self.cache, &handoff, |token| {
			let command = ["tern", "acp", agent, "--handoff", token].map(str::to_owned);
			let launch =
				Launch { cwd: Some(request.cwd.to_string_lossy().into_owned()), ..Launch::default() };
			Script::connect_to(&self.socket)
				.and_then(|mut script| script.split_with_args(self.block, Axis::Row, &launch, &command))
				.map(|created| created.block)
				.map_err(|error| error.to_string())
		})
	}

	fn focus(&self, block: u64) -> Result<(), String> {
		Script::connect_to(&self.socket)
			.and_then(|mut script| script.focus(block))
			.map_err(|error| error.to_string())
	}
}
