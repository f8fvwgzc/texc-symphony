//! The operator's way into a running turn: an [`Inbox`] of [`Command`]s.
//!
//! The run owner keeps the [`Inbox`] and hands out [`InboxSender`]s (the HTTP API, the CLI, ...).
//! A steerable turn ([`crate::AppServerSession::run_turn_steerable`]) reads new commands while the
//! turn is active and delivers them to the agent. Whatever it could not deliver live goes back
//! with [`Inbox::requeue`]; the owner collects it with [`Inbox::drain`] between turns and runs it
//! as the next turn's prompt, so a message is never silently dropped.

use std::collections::VecDeque;
use std::fmt;

use tokio::sync::mpsc;

/// One message from the operator to a running task.
#[derive(Clone, PartialEq, Eq)]
pub struct Command {
    /// What to tell the agent.
    pub text: String,
    /// `false`: add the text to the active turn (steer). `true`: interrupt the active turn and run
    /// the text as the next one (redirect).
    pub interrupt: bool,
}

/// `Debug` leaves the text out: it may contain secrets and must not reach logs by accident.
impl fmt::Debug for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Command")
            .field("text_bytes", &self.text.len())
            .field("interrupt", &self.interrupt)
            .finish()
    }
}

/// The run has ended, so nobody reads the inbox any more; the command is handed back.
#[derive(Debug, thiserror::Error)]
#[error("the run has ended; the command was not delivered")]
pub struct InboxClosed(pub Command);

/// The sending half of an [`Inbox`]; clone it freely.
#[derive(Debug, Clone)]
pub struct InboxSender(mpsc::UnboundedSender<Command>);

impl InboxSender {
    /// Queues `command` for the run. Never blocks; fails once the [`Inbox`] is dropped.
    pub fn send(&self, command: Command) -> Result<(), InboxClosed> {
        self.0.send(command).map_err(|err| InboxClosed(err.0))
    }
}

/// The receiving half: commands that arrived, plus the ones put back for the next turn.
#[derive(Debug)]
pub struct Inbox {
    rx: mpsc::UnboundedReceiver<Command>,
    requeued: VecDeque<Command>,
}

impl Inbox {
    /// A new, empty inbox and the sender that feeds it.
    pub fn channel() -> (InboxSender, Self) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            InboxSender(tx),
            Self {
                rx,
                requeued: VecDeque::new(),
            },
        )
    }

    /// Everything queued so far, requeued commands first, in order. Never waits.
    pub fn drain(&mut self) -> Vec<Command> {
        let mut commands: Vec<Command> = self.requeued.drain(..).collect();
        while let Ok(command) = self.rx.try_recv() {
            commands.push(command);
        }
        commands
    }

    /// Puts `command` back to be delivered by the next [`Self::drain`], after the commands
    /// requeued before it.
    pub fn requeue(&mut self, command: Command) {
        self.requeued.push_back(command);
    }

    /// The next command that was *sent* (never a requeued one, or a refused steer would come
    /// straight back); `None` once every sender is gone and the channel is empty. Cancel-safe.
    pub(crate) async fn recv_new(&mut self) -> Option<Command> {
        self.rx.recv().await
    }

    /// Moves the commands sent so far behind the requeued ones: they arrived before the turn
    /// about to start, so the owner runs them between turns instead of a turn steering them.
    pub(crate) fn defer_queued(&mut self) {
        while let Ok(command) = self.rx.try_recv() {
            self.requeued.push_back(command);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(text: &str, interrupt: bool) -> Command {
        Command {
            text: text.to_owned(),
            interrupt,
        }
    }

    fn texts(commands: &[Command]) -> Vec<&str> {
        commands.iter().map(|c| c.text.as_str()).collect()
    }

    #[test]
    fn drain_returns_requeued_commands_before_new_ones_and_empties_the_inbox() {
        let (sender, mut inbox) = Inbox::channel();
        sender.send(command("new 1", false)).unwrap();
        inbox.requeue(command("old 1", false));
        sender.send(command("new 2", true)).unwrap();
        inbox.requeue(command("old 2", true));

        let drained = inbox.drain();
        assert_eq!(texts(&drained), ["old 1", "old 2", "new 1", "new 2"]);
        assert!(drained[1].interrupt && drained[3].interrupt);
        assert!(inbox.drain().is_empty());
    }

    #[test]
    fn send_fails_after_the_inbox_is_dropped_and_hands_the_command_back() {
        let (sender, inbox) = Inbox::channel();
        let clone = sender.clone();
        drop(inbox);
        let InboxClosed(back) = sender.send(command("late", false)).unwrap_err();
        assert_eq!(back.text, "late");
        assert!(clone.send(command("later", true)).is_err());
    }

    #[test]
    fn debug_does_not_print_the_text() {
        let shown = format!("{:?}", command("sk-secret-token", false));
        assert!(!shown.contains("sk-secret"), "{shown}");
    }

    #[test]
    fn defer_queued_keeps_arrival_order_behind_requeued_commands() {
        let (sender, mut inbox) = Inbox::channel();
        inbox.requeue(command("requeued", false));
        sender.send(command("sent 1", false)).unwrap();
        inbox.defer_queued();
        sender.send(command("sent 2", false)).unwrap();
        assert_eq!(
            texts(&inbox.drain()),
            ["requeued", "sent 1", "sent 2"].as_slice()
        );
    }

    #[tokio::test]
    async fn recv_new_skips_requeued_commands_and_ends_when_senders_are_gone() {
        let (sender, mut inbox) = Inbox::channel();
        inbox.requeue(command("requeued", false));
        sender.send(command("sent", false)).unwrap();
        assert_eq!(inbox.recv_new().await.unwrap().text, "sent");
        drop(sender);
        assert!(inbox.recv_new().await.is_none());
        assert_eq!(texts(&inbox.drain()), ["requeued"].as_slice());
    }
}
