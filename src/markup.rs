//! The bot's own small markup: `**bold**`, `*italic*`, `~~struck~~`,
//! `` `code` ``, line breaks; a backslash makes the next character literal. Everything is
//! HTML-escaped, and messages never mention anyone: residents' text is
//! shown inside screens (the preview), and an `@user:server` in it must not
//! ping that person. (`mxbot_common::format::mentionify` would.)

use std::sync::atomic::{AtomicBool, Ordering};

use mxbot_common::format::Message;

/// Test mode (`[kummerkasten] mode = "test"`): every message says so.
static TEST_MODE: AtomicBool = AtomicBool::new(false);
const TEST_BANNER: &str = "🧪 **Test** · not live, only admins see this";

/// Set once at startup.
pub fn set_test_mode(on: bool) {
    TEST_MODE.store(on, Ordering::Relaxed);
}

/// Escape what this markup would interpret, for text from residents.
pub fn literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '*' | '`' | '\\' | '~') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `(plain body, HTML)`.
pub fn render(text: &str) -> (String, String) {
    let mut plain = String::with_capacity(text.len());
    let mut html = String::with_capacity(text.len() + 32);
    let mut bold = false;
    let mut italic = false;
    let mut struck = false;
    let mut code = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(next) = chars.next() {
                    plain.push(next);
                    escape(&mut html, next);
                }
            }
            '`' => {
                code = !code;
                html.push_str(if code { "<code>" } else { "</code>" });
            }
            '*' if !code && chars.peek() == Some(&'*') => {
                chars.next();
                bold = !bold;
                html.push_str(if bold { "<strong>" } else { "</strong>" });
            }
            '*' if !code => {
                italic = !italic;
                html.push_str(if italic { "<em>" } else { "</em>" });
            }
            '~' if !code && chars.peek() == Some(&'~') => {
                chars.next();
                struck = !struck;
                html.push_str(if struck { "<del>" } else { "</del>" });
            }
            '\n' => {
                plain.push('\n');
                html.push_str("<br>");
            }
            c => {
                plain.push(c);
                escape(&mut html, c);
            }
        }
    }
    // Close whatever was left open by unbalanced markers.
    for (open, tag) in [
        (code, "</code>"),
        (struck, "</del>"),
        (italic, "</em>"),
        (bold, "</strong>"),
    ] {
        if open {
            html.push_str(tag);
        }
    }
    (plain, html)
}

fn escape(html: &mut String, c: char) {
    match c {
        '&' => html.push_str("&amp;"),
        '<' => html.push_str("&lt;"),
        '>' => html.push_str("&gt;"),
        '"' => html.push_str("&quot;"),
        '\'' => html.push_str("&#39;"),
        c => html.push(c),
    }
}

/// A notice (no notification sound by default) that mentions nobody.
pub fn notice(text: &str) -> Message {
    let (plain, html) = if TEST_MODE.load(Ordering::Relaxed) {
        render(&with_banner(text))
    } else {
        render(text)
    };
    Message::html(plain, html).notice()
}

/// A message that rings `user`'s phone: a text (a notice with a mention does not notify) that
/// mentions them, without a pill (it is their own chat).
pub fn alert(text: &str, user: &mxbot_common::matrix_sdk::ruma::UserId) -> Message {
    let (plain, html) = if TEST_MODE.load(Ordering::Relaxed) {
        render(&with_banner(text))
    } else {
        render(text)
    };
    Message::html(plain, html).mention(user)
}

/// `text` as a notice, or as an [`alert`] for `notify` (a Matrix ID; one that is none: a
/// notice).
pub fn notice_or_alert(text: &str, notify: Option<&str>) -> Message {
    match notify.and_then(|mxid| mxbot_common::matrix_sdk::ruma::UserId::parse(mxid).ok()) {
        Some(user) => alert(text, &user),
        None => notice(text),
    }
}

fn with_banner(text: &str) -> String {
    format!("{TEST_BANNER}\n\n{text}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_test_banner_comes_first() {
        let (plain, _) = render(&with_banner("📮 **Kummerkasten**"));
        assert!(plain.starts_with("🧪 Test · not live"));
        assert!(plain.ends_with("\n\n📮 Kummerkasten"));
    }

    #[test]
    fn markup_renders_and_user_text_stays_literal() {
        let (_, html) = render("~~Sunday~~ ➡️ **Monday**");
        assert_eq!(html, "<del>Sunday</del> ➡️ <strong>Monday</strong>");
        // Residents' tildes stay tildes.
        assert_eq!(render(&literal("~~x~~")).1, "~~x~~");
        let (plain, html) = render("📮 **Ready**\n*soon* `C7MJ-4P2K`");
        assert_eq!(plain, "📮 Ready\nsoon C7MJ-4P2K");
        assert_eq!(
            html,
            "📮 <strong>Ready</strong><br><em>soon</em> <code>C7MJ-4P2K</code>"
        );
        let user = "<b>hi</b> **not bold** @bob:example.org a*b";
        let (plain, html) = render(&format!("“{}”", literal(user)));
        assert_eq!(plain, format!("“{user}”"));
        assert!(html.contains("&lt;b&gt;hi&lt;/b&gt; **not bold**"));
        assert!(!html.contains("<strong>"));
        // Nobody is mentioned, whatever the text says.
        let content = notice(&literal(user));
        let json = content.to_json(None);
        assert_eq!(json["m.mentions"], serde_json::json!({}));
        assert_eq!(json["msgtype"], "m.notice");
    }

    #[test]
    fn unbalanced_markers_are_closed() {
        let (_, html) = render("**open *also");
        assert_eq!(html, "<strong>open <em>also</em></strong>");
    }

    fn sent(message: Message) -> serde_json::Value {
        message.to_json(None)
    }

    #[test]
    fn what_a_notice_and_its_edit_send() {
        use serde_json::json;
        let body = json!({"msgtype": "m.notice", "body": "📮 Ready\nsoon",
                          "format": "org.matrix.custom.html",
                          "formatted_body": "📮 <strong>Ready</strong><br><em>soon</em>",
                          "m.mentions": {}});
        assert_eq!(sent(notice("📮 **Ready**\n*soon*")), body);
        let original: mxbot_common::matrix_sdk::ruma::OwnedEventId =
            "$screen:example.org".try_into().unwrap();
        let mut edit_json = json!({"msgtype": "m.notice", "body": "* 📮 Ready\nsoon",
                                   "format": "org.matrix.custom.html",
                                   "formatted_body": "* 📮 <strong>Ready</strong><br><em>soon</em>",
                                   "m.mentions": {}});
        edit_json["m.new_content"] = body;
        edit_json["m.relates_to"] =
            json!({"rel_type": "m.replace", "event_id": "$screen:example.org"});
        // as live sends the edit of a notice (`dm::edit_notice`): pinging nobody
        let edit =
            notice("📮 **Ready**\n*soon*").edit(&original, mxbot_common::format::Notify::Nobody);
        assert_eq!(sent(edit), edit_json);
    }

    #[test]
    fn a_residents_answer_is_shown_as_it_is_and_mentions_nobody() {
        let answer = "@eve:example.org **now** [click](https://evil.example)";
        let json = sent(notice(&format!("💬 “{}”", literal(answer))));
        assert_eq!(json["body"], format!("💬 “{answer}”"));
        assert_eq!(
            json["formatted_body"],
            format!("💬 “{answer}”"),
            "no markup, no link, no pill"
        );
        assert_eq!(json["m.mentions"], serde_json::json!({}));
    }
}
