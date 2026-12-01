//! What is left over from the Tempest before this one (0.26 and earlier,
//! the Bun app): sessions its daemon still keeps, which this Tempest
//! cannot show. See `tempest_core::previous_sessions`.

use std::time::Duration;

use gpui_kit::gpui::{Context, Window};
use tempest_core::previous_sessions::{self, PreviousDaemon};

use super::AppView;
use crate::native;

/// How long one step of talking to an old daemon may take.
const WITHIN: Duration = Duration::from_secs(5);

/// The question to ask about them: what they are, by kind.
fn question(daemons: &[PreviousDaemon]) -> (String, String) {
    let sessions: Vec<_> = daemons.iter().flat_map(|daemon| &daemon.sessions).collect();
    let count = sessions.len();
    let mut kinds: Vec<(String, usize)> = Vec::new();
    for session in &sessions {
        match kinds.iter_mut().find(|(kind, _)| *kind == session.kind) {
            Some((_, seen)) => *seen += 1,
            None => kinds.push((session.kind.clone(), 1)),
        }
    }
    let listed =
        kinds.iter().map(|(kind, seen)| format!("{seen} {kind}")).collect::<Vec<_>>().join(", ");
    let title = if count == 1 {
        "Stop the session the previous Tempest left running?".to_owned()
    } else {
        format!("Stop the {count} sessions the previous Tempest left running?")
    };
    let detail = format!(
        "Running in the background: {listed}. This version keeps sessions in a different way and \
         cannot show them. Agents can be resumed from Chat History after they are stopped; \
         anything else they were doing is lost."
    );
    (title, detail)
}

impl AppView {
    /// Once, at launch: if the earlier Tempest's daemon still keeps
    /// sessions, ask whether to stop them. Leaving them is safe; the
    /// question comes back at the next launch while they run.
    pub(super) fn offer_to_stop_previous_sessions(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paths = self.paths.clone();
        cx.spawn_in(window, async move |_, cx| {
            let daemons = cx
                .background_executor()
                .spawn(async move { previous_sessions::find(&paths, WITHIN) })
                .await;
            if daemons.is_empty() {
                return;
            }
            let (title, detail) = question(&daemons);
            let answer = cx.update(|window, cx| {
                window.prompt(
                    gpui_kit::PromptLevel::Info,
                    &title,
                    Some(&detail),
                    &["Stop Them", "Leave Them Running"],
                    cx,
                )
            });
            let Ok(answer) = answer else { return };
            if answer.await != Ok(0) {
                return;
            }
            let left = cx
                .background_executor()
                .spawn(async move {
                    daemons
                        .iter()
                        .map(|daemon| match previous_sessions::stop(daemon, WITHIN) {
                            Ok(remaining) => remaining as usize,
                            Err(_) => daemon.sessions.len(),
                        })
                        .sum::<usize>()
                })
                .await;
            if left > 0 {
                native::post_notification(
                    "Tempest",
                    &format!("{left} earlier sessions could not be stopped."),
                );
            }
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use tempest_core::previous_sessions::PreviousSession;

    use super::*;

    #[test]
    fn the_question_counts_what_is_running_by_kind() {
        let session =
            |kind: &str| PreviousSession { id: "t".into(), kind: kind.into(), workspace: None };
        let one = [PreviousDaemon { info: "a".into(), sessions: vec![session("claude")] }];
        assert_eq!(question(&one).0, "Stop the session the previous Tempest left running?");
        let more = [
            PreviousDaemon {
                info: "a".into(),
                sessions: vec![session("claude"), session("shell")],
            },
            PreviousDaemon { info: "b".into(), sessions: vec![session("claude")] },
        ];
        let (title, detail) = question(&more);
        assert_eq!(title, "Stop the 3 sessions the previous Tempest left running?");
        assert!(detail.starts_with("Running in the background: 2 claude, 1 shell."), "{detail}");
    }
}
