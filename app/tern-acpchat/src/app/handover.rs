//! Handing the draft's task to another agent's chat, starting from a task
//! another chat handed over, and the links between the two.

use super::App;
use crate::{
	composer::Attachment,
	handover::{Handover, HandoverRequest, Image, addressed, peers},
	model::{NoticeLink, Tone},
	view::dock::{Delivery, Queued},
};

impl App {
	/// Hands draft `text` over when it starts by naming another agent; false
	/// when it is this chat's to send. The draft comes back when it names no
	/// task yet, or the other agent's block couldn't open.
	pub(super) fn hand_over(&mut self, text: &str) -> bool {
		let peers = peers(&self.launch);
		let Some((peer, task)) = addressed(text, &peers) else {
			return false;
		};
		let Some(pane) = &self.launch.pane else {
			return false;
		};
		if task.is_empty() {
			let draft = format!("@{} ", peer.id);
			self.draft.composer.set(draft, None);
			return true;
		}
		let mut images = Vec::new();
		let mut files = Vec::new();
		for (_, attachment) in self.draft.composer.attachments() {
			match attachment {
				Attachment::Image { data, mime, .. } => images.push(Image::new(mime, data)),
				Attachment::Media { path, .. } => files.push(path.clone()),
			}
		}
		let request = HandoverRequest {
			to:       &peer.to,
			cwd:      &self.launch.cwd,
			add_dirs: &self.launch.add_dirs,
			handover: Handover {
				from: self.launch.agent.name.clone(),
				block: pane.block(),
				task: task.to_owned(),
				recap: self.transcript.recap(&self.launch.agent.name),
				images,
				files,
			},
		};
		match pane.hand_over(&request) {
			Ok(block) => {
				let note = stencil_i18n::tr!("app_handover.handed_over_to", agent = peer.name);
				self.draft.composer.take_attachments();
				self
					.transcript
					.notice_link(Tone::Success, note, NoticeLink::Block(block));
			},
			Err(error) => {
				self.transcript.notice(
					Tone::Error,
					stencil_i18n::tr!("app_handover.can_t_hand_the_task_over", error = error),
				);
				self.draft.composer.set(text, None);
			},
		}
		true
	}

	/// Starts from the task this chat was opened for, if any: it goes first
	/// once the queue drains, the conversation it comes from with it.
	pub(super) fn take_handover(&mut self) {
		let Some(Handover { from, block, task, recap, images, files }) = self.launch.handover.take()
		else {
			return;
		};
		self.transcript.notice_link(
			Tone::Info,
			stencil_i18n::tr!("app_handover.handed_over_from", agent = from),
			NoticeLink::Block(block),
		);
		self.transcript.handed(recap);
		self.prompts.queue.insert(0, Queued {
			text:        task,
			attachments: images
				.into_iter()
				.filter_map(|image| Some(Attachment::new(image.bytes()?, image.mime)))
				.chain(files.iter().filter_map(|path| Attachment::media(path)))
				.collect(),
			delivery:    Delivery::Interrupt,
		});
	}

	/// Shows the block a notice links to.
	pub(super) fn show_block(&mut self, block: u64) {
		if let Some(pane) = &self.launch.pane
			&& let Err(error) = pane.focus(block)
		{
			self.transcript.notice(Tone::Error, error);
		}
	}
}
