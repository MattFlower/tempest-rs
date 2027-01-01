//! What a notification says, and sealing it so that only the user's
//! phones can read it (docs/companion-api.md, "The sealed text").

use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use tempest_core::companion::store::{base64_encode, hex, random, sha256};

use super::decide::News;
use crate::api::{Notice, NoticeAgent, NoticeKind};

pub const KEY_BYTES: usize = 32;
/// The text is padded to a multiple of this, so that its length says
/// little.
const PAD_TO: usize = 256;
/// The most it may be, padded: 2,448 characters once sealed.
const MOST: usize = 7 * PAD_TO;
/// How many agents one notification names.
const AGENTS: usize = 8;
/// How many of them it says something about.
const LINES: usize = 4;
/// The longest title, and the longest line, in characters.
const TITLE: usize = 120;
const LINE: usize = 100;

/// The name of a key, which gives nothing of it away.
pub fn key_id(key: &[u8; KEY_BYTES]) -> String {
    let named = [b"tempest notice key v1".as_slice(), key].concat();
    hex(&sha256(&named)[..8])
}

/// What is bound to the text without being in it.
pub fn additional_data(key_id: &str, record: &str) -> String {
    format!("tempest notice v1\n{key_id}\n{record}")
}

/// At most `most` characters, and none that would break a line or hide
/// what is there. A name can be anything, and this is read on a locked
/// screen, so no passwords or tokens either.
fn clean(text: &str, most: usize) -> String {
    let text = tempest_core::redact::without_secrets_in_plain_output(text);
    let breaks = |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}');
    let text: String = text.chars().filter(|c| !breaks(*c)).collect();
    if text.chars().count() <= most {
        return text;
    }
    let mut short: String = text.chars().take(most - 1).collect();
    short.push('…');
    short
}

fn title_of(news: &[&News]) -> String {
    let all = |kind| news.iter().all(|item| item.kind == kind);
    let count = news.len();
    if all(NoticeKind::NeedsInput) {
        format!("{count} agents are waiting for your input")
    } else if all(NoticeKind::Finished) {
        format!("{count} agents finished")
    } else if all(NoticeKind::Exited) {
        format!("{count} agents ended")
    } else {
        format!("{count} agents have news")
    }
}

/// The notification about all of `news`, in no more than fits.
pub fn notice(id: &str, news: &[News], update: bool, now: u64) -> Notice {
    let mut sorted: Vec<&News> = news.iter().collect();
    sorted.sort_by_key(|item| (item.kind, item.at));
    let (title, body) = match sorted.as_slice() {
        [one] => (clean(&one.title, TITLE), clean(&one.body, LINE)),
        several => {
            let line = |item: &&News| clean(&format!("{}: {}", item.title, item.body), LINE);
            let mut lines: Vec<String> = several.iter().take(LINES).map(line).collect();
            if several.len() > LINES {
                lines.push(format!("and {} more", several.len() - LINES));
            }
            (title_of(several), lines.join("\n"))
        }
    };
    let agents = sorted.iter().take(AGENTS).map(|item| NoticeAgent {
        id: item.agent.clone(),
        kind: item.kind,
        at: item.at,
        worktree_id: item.worktree_id.clone(),
    });
    let mut notice = Notice {
        id: id.to_owned(),
        sent_at: now,
        title,
        body,
        agents: agents.collect(),
        more: sorted.len().saturating_sub(AGENTS) as u32,
        update,
    };
    // Names of any length may be in there.
    while text_of(&notice).len() > MOST {
        if notice.agents.pop().is_some() {
            notice.more += 1;
        } else if notice.body.pop().is_none() {
            break;
        }
    }
    notice
}

fn text_of(notice: &Notice) -> Vec<u8> {
    serde_json::to_vec(notice).expect("a notice is JSON")
}

/// Seal it for the phones that have `key`.
pub fn seal(notice: &Notice, key: &[u8; KEY_BYTES]) -> String {
    seal_with(notice, key, random::<12>())
}

/// With a nonce of the caller's, for the test vector. One must never be
/// used twice with the same key.
pub fn seal_with(notice: &Notice, key: &[u8; KEY_BYTES], nonce: [u8; 12]) -> String {
    let key_id = key_id(key);
    let mut text = text_of(notice);
    text.resize(text.len().div_ceil(PAD_TO) * PAD_TO, b' ');
    let cipher = UnboundKey::new(&CHACHA20_POLY1305, key).expect("a key of 32 bytes");
    LessSafeKey::new(cipher)
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(additional_data(&key_id, &notice.id)),
            &mut text,
        )
        .expect("a text this short can be sealed");
    format!("v1.{key_id}.{}", base64_encode(&[nonce.as_slice(), &text].concat()))
}

/// What a phone does to read one. Only tests need it here.
pub fn open(sealed: &str, record: &str, key: &[u8; KEY_BYTES]) -> Option<Notice> {
    let mut parts = sealed.split('.');
    let (version, name, text) = (parts.next()?, parts.next()?, parts.next()?);
    if version != "v1" || name != key_id(key) || parts.next().is_some() {
        return None;
    }
    let mut bytes = tempest_core::companion::store::base64_decode(text)?;
    let nonce = Nonce::try_assume_unique_for_key(bytes.get(..12)?).ok()?;
    let cipher = LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, key).ok()?);
    let opened = cipher
        .open_within(nonce, Aad::from(additional_data(name, record)), &mut bytes, 12..)
        .ok()?;
    serde_json::from_slice(opened).ok()
}

#[cfg(test)]
mod tests {
    use tempest_core::attention::{BODY_NEEDS_INPUT, BODY_TURN_FINISHED};

    use super::*;

    fn body_of(kind: NoticeKind) -> &'static str {
        match kind {
            NoticeKind::NeedsInput => BODY_NEEDS_INPUT,
            NoticeKind::Finished => BODY_TURN_FINISHED,
            NoticeKind::Exited => "Ended",
        }
    }

    fn news(agent: &str, kind: NoticeKind, title: &str) -> News {
        News {
            agent: agent.into(),
            key: "1.turn.1".into(),
            kind,
            at: 5,
            title: title.into(),
            body: body_of(kind).into(),
            worktree_id: Some("w1".into()),
            ready: None,
        }
    }

    #[test]
    fn one_agent_is_named_as_on_the_desktop_and_several_are_counted() {
        let one = notice("r", &[news("a", NoticeKind::NeedsInput, "fix-login · Claude")], false, 9);
        assert_eq!(
            (one.title.as_str(), one.body.as_str()),
            ("fix-login · Claude", BODY_NEEDS_INPUT)
        );
        assert_eq!((one.sent_at, one.more, one.agents.len()), (9, 0, 1));

        let mixed = notice(
            "r",
            &[
                news("a", NoticeKind::Finished, "one · Claude"),
                news("b", NoticeKind::NeedsInput, "two · Codex"),
            ],
            true,
            9,
        );
        assert_eq!(mixed.title, "2 agents have news");
        // What needs the person first comes first.
        assert_eq!(
            mixed.body,
            "two · Codex: Waiting for your input\none · Claude: Finished its turn"
        );
        assert_eq!(mixed.agents[0].id, "b");
        assert!(mixed.update);

        let many: Vec<News> =
            (0..11).map(|n| news(&format!("a{n}"), NoticeKind::Finished, "x · Pi")).collect();
        let many = notice("r", &many, false, 9);
        assert_eq!(many.title, "11 agents finished");
        assert!(many.body.ends_with("\nand 7 more"), "{}", many.body);
        assert_eq!((many.agents.len(), many.more), (8, 3));
    }

    #[test]
    fn only_the_same_key_and_the_same_record_open_it() {
        let key = random::<KEY_BYTES>();
        let notice = notice("rec-1", &[news("a", NoticeKind::Finished, "x · Pi")], false, 9);
        let sealed = seal(&notice, &key);
        assert_eq!(open(&sealed, "rec-1", &key), Some(notice.clone()));
        assert_eq!(open(&sealed, "rec-2", &key), None, "put in another record");
        assert_eq!(open(&sealed, "rec-1", &random::<KEY_BYTES>()), None, "another key");
        let mut changed = sealed.clone().into_bytes();
        let middle = changed.len() / 2;
        changed[middle] = if changed[middle] == b'A' { b'B' } else { b'A' };
        assert_eq!(open(&String::from_utf8(changed).unwrap(), "rec-1", &key), None, "changed");
        assert_ne!(seal(&notice, &key), sealed, "a nonce of its own each time");
    }

    #[test]
    fn a_sealed_text_fits_a_push_and_its_length_says_little() {
        let key = random::<KEY_BYTES>();
        let len = |news: &[News]| seal(&notice(&"f".repeat(32), news, true, u64::MAX), &key).len();
        let short = news("a", NoticeKind::Finished, "x · Pi");
        let longer = news("a", NoticeKind::NeedsInput, "fix-the-login-loop · Claude");
        assert_eq!(len(&[short]), len(&[longer]));
        for name in ["n".repeat(5000), "\u{1F468}\u{200D}\u{1F469}".repeat(900), "\"\\".repeat(900)]
        {
            let many: Vec<News> = (0..40)
                .map(|n| news(&format!("{n}-{}", "i".repeat(300)), NoticeKind::NeedsInput, &name))
                .collect();
            assert!(len(&many) <= 2448, "{}", len(&many));
            assert!(len(&many[..1]) <= 2448);
        }
        let odd =
            notice("r", &[news("a", NoticeKind::Finished, "a\nb\u{7}\u{2028}c\u{2029}")], false, 1);
        assert_eq!(odd.title, "abc");
    }

    #[test]
    fn a_secret_in_a_name_stays_on_the_mac() {
        let secret = "demo · API_TOKEN=example-only-123";
        for count in [1, 2] {
            let news = vec![news("a", NoticeKind::Finished, secret); count];
            let notice = notice("r", &news, false, 1);
            let all = format!("{} {}", notice.title, notice.body);
            assert!(!all.contains("example-only-123") && all.contains("demo"), "{all}");
        }
        for plain in ["fix-login · Claude", "TEM-12: Fix the token refresh · Codex", "a/b_c · Pi"]
        {
            let notice = notice("r", &[news("a", NoticeKind::Finished, plain)], false, 1);
            assert_eq!(notice.title, plain);
        }
    }
}
