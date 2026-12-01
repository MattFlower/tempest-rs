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
         cannot show them. Stopped, their agents pick their conversations up again in the \
         tabs that open next; anything else they were doing is lost. Left running, an agent \
         tab that opens next resumes the same conversation beside the one still going."
    );
    (title, detail)
}

impl AppView {
    /// At launch, before any workspace is opened: the earlier Tempest's
    /// daemon still keeps sessions, so ask whether to stop them, and open
    /// the workspace only once that is answered. Leaving them is safe;
    /// the question comes back at the next launch while they run.
    pub(super) fn offer_to_stop_previous_sessions(
        &mut self,
        daemons: Vec<PreviousDaemon>,
        then_select: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (title, detail) = question(&daemons);
        let answer = window.prompt(
            gpui_kit::PromptLevel::Info,
            &title,
            Some(&detail),
            &["Stop Them", "Leave Them Running"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await == Ok(0) {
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
                    let _ = this.update(cx, |_, cx| {
                        native::post_notification(
                            "tempest-earlier-sessions",
                            "Tempest",
                            &format!("{left} earlier sessions could not be stopped."),
                            cx,
                        )
                    });
                }
            }
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(path) = then_select {
                    this.select_workspace(&path, window, cx);
                }
            });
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
