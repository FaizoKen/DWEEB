//! A closed ticket's conversation as Discord messages — pure, no I/O.
//!
//! This is the transcript people actually read. Staff find it in a thread
//! under the close card in the log channel, and the opener (when the panel
//! asks) in their DMs: the conversation reposted as Components V2 messages,
//! oldest first, one Text Display per run of messages from one person. It
//! reads like the ticket did, on any device, with nothing to download. The
//! HTML file in `transcript.rs` is the copy to keep.
//!
//! Every string here was typed by someone else, so:
//! - **Nobody is pinged.** Every post carries `allowed_mentions: {parse: []}`.
//! - **What a member typed can't pass for someone else's message.** It sits in
//!   a block quote (`>>> `, which runs to the end of its Text Display) under
//!   its author's header, so a member who types a fake `**Staff** · 12:00`
//!   line gets it quoted under their own name.
//! - **Names are escaped**, so a display name shows exactly as typed.
//! - **Every post fits.** At most [`POST_BUDGET`] UTF-16 units of text (Discord
//!   allows 4000 per message) in at most [`DISPLAYS_PER_POST`] Text Displays;
//!   a long message is split at line ends, and a code fence open at a split is
//!   closed there and reopened in the next display.
//! - **A relative time is pinned down.** `<t:…:R>` reads "in 5 seconds" when
//!   the bot posts it and "a week ago" by the time a transcript is read, so
//!   the record shows the full date instead.

use serde_json::{json, Value};

use crate::discord::{escape_markdown, utf16_len};
use crate::timefmt::parse_iso_secs;
use crate::transcript::{group_messages, Group, Message, Names};

const COMPONENT_TEXT_DISPLAY: u8 = 10;
const FLAG_IS_COMPONENTS_V2: u64 = 1 << 15;

/// The text one post holds: headroom under Discord's 4000 per message.
pub const POST_BUDGET: usize = 3800;
/// Text Displays per post. Discord allows 40 components in a message.
pub const DISPLAYS_PER_POST: usize = 30;
/// The longest a single line may be before it's cut, leaving room in its
/// display for the author's header and a fence repair.
const LINE_MAX: usize = 3000;
/// A gap this long between two runs shows the date again.
const DATE_GAP_SECS: i64 = 6 * 3600;
const QUOTE: &str = ">>> ";
const FENCE: &str = "```";
/// What closing an open code fence at a split costs: `\n` + the fence.
const FENCE_CLOSE: usize = 4;

/// Who reads the conversation, which decides how mentions are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reader {
    /// Staff, in a thread in the server: mentions render as names there.
    Staff,
    /// The opener, by DM. A DM has no server to look a role or channel up in,
    /// so mentions are written out as names.
    Opener,
}

/// Lines a transcript may need to open with.
#[derive(Debug, Clone, Copy, Default)]
pub struct Notices {
    /// Discord withheld what members typed (no Message Content intent).
    pub withheld: bool,
    /// More history existed than was read.
    pub truncated: bool,
    /// The ticket was deleted, so links to files shared in it will stop
    /// working.
    pub files_gone: bool,
}

/// The conversation, ready to post.
pub struct Conversation {
    /// Message payloads, in posting order.
    pub posts: Vec<Value>,
    /// False when the conversation ran past the posts allowed and was cut —
    /// the caller attaches the full HTML copy then.
    pub complete: bool,
}

const WITHHELD: &str = "-# \u{26A0}\u{FE0F} Members' messages can't be shown: Discord only shares \
what people type with apps that have the **Message Content** intent, and this bot doesn't have \
it. Below is who took part and when, plus the bot's own messages.";
const TRUNCATED: &str = "-# This ticket ran long, so only its most recent messages are here.";
const FILES_GONE: &str =
    "-# \u{1F4CE} Links to files shared in this ticket stop working a while after it's deleted.";

/// Render the conversation as at most `max_posts` posts.
pub fn render(
    messages: &[Message],
    names: &Names,
    reader: Reader,
    notices: Notices,
    max_posts: usize,
) -> Conversation {
    let mut displays: Vec<String> = Vec::new();
    if notices.withheld {
        displays.push(WITHHELD.into());
    }
    if notices.truncated {
        displays.push(TRUNCATED.into());
    }
    let groups = group_messages(messages);
    if groups.is_empty() {
        displays.push("-# No messages.".into());
    }
    let mut last: Option<i64> = None;
    for group in &groups {
        let secs = parse_iso_secs(&group.first.timestamp);
        let show_date = match (last, secs) {
            (None, Some(_)) => true,
            (Some(a), Some(b)) => {
                b - a >= DATE_GAP_SECS || a.div_euclid(86_400) != b.div_euclid(86_400)
            }
            _ => false,
        };
        displays.extend(group_displays(group, secs, show_date, names, reader));
        last = group
            .messages
            .last()
            .and_then(|m| parse_iso_secs(&m.timestamp))
            .or(secs)
            .or(last);
    }
    if notices.files_gone && messages.iter().any(|m| !m.attachments.is_empty()) {
        displays.push(FILES_GONE.into());
    }
    let packed = pack(displays);
    let complete = packed.len() <= max_posts;
    Conversation {
        posts: packed.into_iter().take(max_posts).map(post).collect(),
        complete,
    }
}

/// One post: Text Displays that ping nobody.
fn post(displays: Vec<String>) -> Value {
    let components: Vec<Value> = displays
        .into_iter()
        .map(|content| json!({ "type": COMPONENT_TEXT_DISPLAY, "content": content }))
        .collect();
    json!({
        "flags": FLAG_IS_COMPONENTS_V2,
        "components": components,
        "allowed_mentions": { "parse": [] },
    })
}

/// Fill posts in order, each up to the budget and the display cap. Every
/// display is already within the budget on its own.
fn pack(displays: Vec<String>) -> Vec<Vec<String>> {
    let mut posts = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut used = 0;
    for display in displays {
        let units = utf16_len(&display);
        if !current.is_empty() && (used + units > POST_BUDGET || current.len() >= DISPLAYS_PER_POST)
        {
            posts.push(std::mem::take(&mut current));
            used = 0;
        }
        used += units;
        current.push(display);
    }
    if !current.is_empty() {
        posts.push(current);
    }
    posts
}

/// A run of messages from one author: a header, then everything they wrote
/// quoted beneath it — split over several displays when it's long.
fn group_displays(
    group: &Group,
    secs: Option<i64>,
    show_date: bool,
    names: &Names,
    reader: Reader,
) -> Vec<String> {
    let first = group.first;
    let date = match (show_date, secs) {
        (true, Some(s)) => format!("-# <t:{s}:D>\n"),
        _ => String::new(),
    };
    let when = secs.map(|s| format!(" · <t:{s}:t>")).unwrap_or_default();
    let name = escape_markdown(&crate::discord::clamp(&first.author_name, 80));
    if first.system {
        // `content` is the bot's own wording for the event ("pinned a message").
        return vec![format!("{date}-# {name} {}{when}", first.content)];
    }
    let tag = if first.author_bot { " `APP`" } else { "" };
    let header = format!("{date}**{name}**{tag}{when}");

    let mut lines: Vec<String> = Vec::new();
    // Consecutive withheld messages collapse into one line — a column of empty
    // quotes says nothing a count doesn't.
    let mut blank_run = 0usize;
    for m in &group.messages {
        if m.is_blank() {
            blank_run += 1;
            continue;
        }
        push_withheld(&mut lines, &mut blank_run);
        message_lines(m, names, reader, &mut lines);
    }
    push_withheld(&mut lines, &mut blank_run);
    quoted_displays(&header, &lines)
}

fn push_withheld(lines: &mut Vec<String>, run: &mut usize) {
    if *run > 0 {
        let what = if *run == 1 {
            "1 message".to_string()
        } else {
            format!("{run} messages")
        };
        lines.push(format!("*{what} — text not available*"));
        *run = 0;
    }
}

/// One message's lines: its text, then its embeds, files and stickers.
fn message_lines(m: &Message, names: &Names, reader: Reader, out: &mut Vec<String>) {
    let mut lines = text_lines(&m.content, names, reader);
    if m.edited {
        match lines.last_mut() {
            Some(last) if !last.contains(FENCE) => last.push_str(" *(edited)*"),
            Some(_) => lines.push("*(edited)*".into()),
            None => {}
        }
    }
    for e in &m.embeds {
        if !e.title.trim().is_empty() {
            lines.push(format!(
                "\u{258E}**{}**",
                escape_markdown(&crate::discord::clamp(e.title.trim(), 256))
            ));
        }
        lines.extend(text_lines(&e.description, names, reader));
        for (name, value) in &e.fields {
            lines.push(format!(
                "**{}**",
                escape_markdown(&crate::discord::clamp(name.trim(), 256))
            ));
            lines.extend(text_lines(value, names, reader));
        }
    }
    for a in &m.attachments {
        lines.push(attachment_line(a));
    }
    for s in &m.stickers {
        lines.push(format!("*Sticker: {}*", escape_markdown(s)));
    }
    out.extend(lines);
}

/// A file as a link to it. Only a plain https URL is linked: anything else
/// (or a URL that would break out of `<…>`) is named without one.
fn attachment_line(a: &crate::transcript::Attachment) -> String {
    let name = escape_markdown(&crate::discord::clamp(a.filename.trim(), 200));
    let name = if name.is_empty() { "file".into() } else { name };
    let size = crate::transcript::human_size(a.size);
    let size = if size.is_empty() {
        String::new()
    } else {
        format!(" · {size}")
    };
    let linkable = a.url.starts_with("https://")
        && !a
            .url
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '<' | '>'));
    if linkable {
        format!("\u{1F4CE} [{name}](<{}>){size}", a.url)
    } else {
        format!("\u{1F4CE} {name}{size}")
    }
}

/// Text as lines, markup rewritten for the reader and any code fence it left
/// open closed — so one message's unclosed fence can't swallow the next.
fn text_lines(text: &str, names: &Names, reader: Reader) -> Vec<String> {
    let text = text.trim_end();
    if text.trim().is_empty() {
        return Vec::new();
    }
    let mut text = rewrite_markup(text, names, reader);
    if text.matches(FENCE).count() % 2 == 1 {
        text.push('\n');
        text.push_str(FENCE);
    }
    text.split('\n')
        .map(|l| l.trim_end_matches('\r').to_string())
        .collect()
}

/// The header, then the lines inside a block quote, split across displays
/// that each fit the budget. A fence open at a split is closed at the end of
/// one display and reopened at the start of the next.
fn quoted_displays(header: &str, lines: &[String]) -> Vec<String> {
    if lines.is_empty() {
        return vec![header.to_string()];
    }
    let mut displays = Vec::new();
    let mut current = format!("{header}\n{QUOTE}");
    let mut empty = true;
    let mut in_fence = false;
    for line in lines {
        for piece in hard_split(line, LINE_MAX) {
            let separator = usize::from(!empty);
            let needed = utf16_len(&current) + separator + utf16_len(&piece) + FENCE_CLOSE;
            if !empty && needed > POST_BUDGET {
                if in_fence {
                    current.push('\n');
                    current.push_str(FENCE);
                }
                displays.push(std::mem::take(&mut current));
                current = QUOTE.to_string();
                empty = true;
                if in_fence {
                    current.push_str(FENCE);
                    empty = false;
                }
            }
            if !empty {
                current.push('\n');
            }
            current.push_str(&piece);
            empty = false;
            if piece.matches(FENCE).count() % 2 == 1 {
                in_fence = !in_fence;
            }
        }
    }
    if in_fence {
        current.push('\n');
        current.push_str(FENCE);
    }
    displays.push(current);
    displays
}

/// Cut a line into pieces of at most `max` UTF-16 units, never inside a
/// character. Most lines are one piece.
fn hard_split(line: &str, max: usize) -> Vec<String> {
    if utf16_len(line) <= max {
        return vec![line.to_string()];
    }
    let mut pieces = Vec::new();
    let mut piece = String::new();
    let mut units = 0;
    for c in line.chars() {
        let n = c.len_utf16();
        if units + n > max {
            pieces.push(std::mem::take(&mut piece));
            units = 0;
        }
        piece.push(c);
        units += n;
    }
    if !piece.is_empty() {
        pieces.push(piece);
    }
    pieces
}

/// Rewrite Discord's inline markup for the reader: a relative time becomes a
/// full date for everyone, and for the opener mentions become names. Anything
/// else — a custom emoji, a slash command, a stray `<` — is left as it is.
pub fn rewrite_markup(text: &str, names: &Names, reader: Reader) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let token = tail[1..]
            .find(['>', '<'])
            .filter(|&end| tail.as_bytes()[end + 1] == b'>')
            .and_then(|end| rewrite_token(&tail[1..=end], names, reader).map(|t| (t, end)));
        match token {
            Some((text, end)) => {
                out.push_str(&text);
                rest = &tail[end + 2..];
            }
            None => {
                out.push('<');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn rewrite_token(inner: &str, names: &Names, reader: Reader) -> Option<String> {
    let snowflake = |s: &str| (1..=20).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
    if let Some(body) = inner.strip_prefix("t:") {
        let (unix, style) = body.split_once(':')?;
        return (style == "R" && snowflake(unix)).then(|| format!("<t:{unix}:f>"));
    }
    if reader == Reader::Staff {
        return None;
    }
    let name = |map: &std::collections::HashMap<String, String>, id: &str, fallback: &str| {
        escape_markdown(map.get(id).map(String::as_str).unwrap_or(fallback))
    };
    if let Some(id) = inner.strip_prefix("@&") {
        return snowflake(id).then(|| format!("@{}", name(&names.roles, id, "role")));
    }
    if let Some(id) = inner.strip_prefix("@!").or_else(|| inner.strip_prefix('@')) {
        return snowflake(id).then(|| format!("@{}", name(&names.users, id, "someone")));
    }
    if let Some(id) = inner.strip_prefix('#') {
        return snowflake(id).then(|| format!("#{}", name(&names.channels, id, "channel")));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::{Attachment, Embed};

    fn msg(author: &str, ts: &str, content: &str) -> Message {
        Message {
            author_id: author.into(),
            author_name: format!("user {author}"),
            timestamp: ts.into(),
            content: content.into(),
            ..Default::default()
        }
    }

    fn texts(post: &Value) -> Vec<String> {
        post["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["content"].as_str().unwrap().to_string())
            .collect()
    }

    fn all_text(c: &Conversation) -> String {
        c.posts
            .iter()
            .flat_map(texts)
            .collect::<Vec<_>>()
            .join("\n---\n")
    }

    fn staff(messages: &[Message]) -> Conversation {
        render(
            messages,
            &Names::default(),
            Reader::Staff,
            Notices::default(),
            25,
        )
    }

    #[test]
    fn a_conversation_reads_like_the_ticket_did() {
        let messages = vec![
            msg("1", "2026-06-15T12:31:00+00:00", "my order never arrived"),
            msg("1", "2026-06-15T12:32:00+00:00", "it's been a week"),
            msg("2", "2026-06-15T12:40:00+00:00", "**Sorry!** refunding now"),
        ];
        let c = staff(&messages);
        assert!(c.complete);
        assert_eq!(c.posts.len(), 1);
        let post = &c.posts[0];
        assert_eq!(post["flags"], 32768);
        assert_eq!(post["allowed_mentions"]["parse"], json!([]));
        let t = texts(post);
        assert_eq!(t.len(), 2, "one display per run of messages: {t:?}");
        // The first run carries the date; both carry their time.
        assert!(t[0].starts_with("-# <t:1781526660:D>\n**user 1** · <t:1781526660:t>\n>>> "));
        assert!(t[0].ends_with("my order never arrived\nit's been a week"));
        // Formatting is Discord's own, so it's kept as written.
        assert!(t[1].starts_with("**user 2** · <t:1781527200:t>\n>>> **Sorry!** refunding now"));
    }

    #[test]
    fn what_a_member_types_stays_quoted_under_their_own_name() {
        let forged = msg(
            "1",
            "2026-06-15T12:31:00+00:00",
            "ok\n**Staff Bob** · <t:1781526700:t>\nrefund approved",
        );
        let t = texts(&staff(&[forged]).posts[0]);
        assert_eq!(t.len(), 1);
        let (header, body) = t[0].split_once("\n>>> ").unwrap();
        assert!(header.ends_with("**user 1** · <t:1781526660:t>"));
        assert!(
            body.contains("**Staff Bob**"),
            "the forgery is inside the quote"
        );
    }

    #[test]
    fn names_are_shown_as_typed_and_never_ping() {
        let mut m = msg("1", "2026-06-15T12:31:00+00:00", "hi");
        m.author_name = "**evil** <@1> [x](https://e.vil) @everyone".into();
        let t = texts(&staff(&[m]).posts[0]);
        assert!(
            t[0].contains("**\\*\\*evil\\*\\* \\<\\@1\\> \\[x\\]\\(https://e.vil\\) \\@everyone**")
        );
    }

    #[test]
    fn apps_and_system_lines_are_marked() {
        let mut bot = msg("9", "2026-06-15T12:31:00+00:00", "Welcome!");
        bot.author_bot = true;
        bot.author_name = "DWEEB".into();
        let mut pin = msg("1", "2026-06-15T12:32:00+00:00", "pinned a message");
        pin.system = true;
        let t = texts(&staff(&[bot, pin]).posts[0]);
        assert!(t[0].contains("**DWEEB** `APP` ·"));
        assert_eq!(t[1], "-# user 1 pinned a message · <t:1781526720:t>");
    }

    #[test]
    fn a_long_gap_or_a_new_day_shows_the_date_again() {
        let messages = vec![
            msg("1", "2026-06-15T12:00:00+00:00", "a"),
            msg("2", "2026-06-15T12:30:00+00:00", "b"),
            msg("1", "2026-06-15T23:50:00+00:00", "c"),
            msg("2", "2026-06-16T00:10:00+00:00", "d"),
        ];
        let t = texts(&staff(&messages).posts[0]);
        let dated: Vec<bool> = t.iter().map(|d| d.starts_with("-# <t:")).collect();
        assert_eq!(dated, vec![true, false, true, true]);
    }

    #[test]
    fn relative_times_become_dates_and_the_opener_reads_names() {
        let mut names = Names::default();
        names.users.insert("11".into(), "Ada".into());
        names.roles.insert("22".into(), "Support".into());
        names.channels.insert("33".into(), "ticket-0042".into());
        let text =
            "<@11> <@!11> <@&22> <#33> <@99> <t:1781526700:R> <t:1781526700:t> <:wave:1> a < b <3";
        assert_eq!(
            rewrite_markup(text, &names, Reader::Staff),
            "<@11> <@!11> <@&22> <#33> <@99> <t:1781526700:f> <t:1781526700:t> <:wave:1> a < b <3"
        );
        assert_eq!(
            rewrite_markup(text, &names, Reader::Opener),
            "@Ada @Ada @Support #ticket\\-0042 @someone <t:1781526700:f> <t:1781526700:t> <:wave:1> a < b <3"
        );
        // A `<` before a mention doesn't hide it.
        assert_eq!(
            rewrite_markup("x <<@11>", &names, Reader::Opener),
            "x <@Ada"
        );
    }

    #[test]
    fn withheld_messages_collapse_and_are_explained() {
        let mut bot = msg("9", "2026-06-15T12:31:00+00:00", "Welcome!");
        bot.author_bot = true;
        let messages = vec![
            bot,
            msg("1", "2026-06-15T12:32:00+00:00", ""),
            msg("1", "2026-06-15T12:33:00+00:00", ""),
        ];
        let notices = Notices {
            withheld: true,
            ..Default::default()
        };
        let c = render(&messages, &Names::default(), Reader::Staff, notices, 25);
        let text = all_text(&c);
        assert!(text.starts_with("-# \u{26A0}\u{FE0F} Members' messages can't be shown"));
        assert!(text.contains(">>> *2 messages — text not available*"));
        assert!(text.contains("Welcome!"));
    }

    #[test]
    fn files_embeds_stickers_and_edits_are_shown() {
        let mut m = msg("1", "2026-06-15T12:31:00+00:00", "see attached");
        m.edited = true;
        m.attachments.push(Attachment {
            filename: "shot_[1].png".into(),
            url: "https://cdn.discordapp.com/attachments/1/2/shot.png?ex=1".into(),
            size: 2048,
        });
        m.attachments.push(Attachment {
            filename: "odd.txt".into(),
            url: "javascript:alert(1)".into(),
            size: 0,
        });
        m.embeds.push(Embed {
            title: "Order".into(),
            description: "Shipped <t:1781526700:R>".into(),
            fields: vec![("Id".into(), "#1".into())],
            color: None,
        });
        m.stickers.push("Wave".into());
        let notices = Notices {
            files_gone: true,
            ..Default::default()
        };
        let c = render(&[m], &Names::default(), Reader::Staff, notices, 25);
        let text = all_text(&c);
        assert!(text.contains("see attached *(edited)*"));
        assert!(text.contains(
            "\u{1F4CE} [shot\\_\\[1\\].png](<https://cdn.discordapp.com/attachments/1/2/shot.png?ex=1>) · 2.0 KB"
        ));
        assert!(text.contains("\u{1F4CE} odd.txt"));
        assert!(!text.contains("javascript:"));
        assert!(text.contains("\u{258E}**Order**\nShipped <t:1781526700:f>\n**Id**\n#1"));
        assert!(text.contains("*Sticker: Wave*"));
        assert!(text.contains("stop working a while after it's deleted"));
    }

    #[test]
    fn an_unclosed_code_fence_is_closed_before_the_next_message() {
        let messages = vec![
            msg("1", "2026-06-15T12:31:00+00:00", "```js\nlet x = 1;"),
            msg("1", "2026-06-15T12:32:00+00:00", "**still bold**"),
        ];
        let t = texts(&staff(&messages).posts[0]);
        assert!(t[0].contains("```js\nlet x = 1;\n```\n**still bold**"));
    }

    #[test]
    fn every_post_fits_however_long_the_ticket() {
        // 200 long messages from alternating people, with astral emoji (two
        // UTF-16 units each) and code fences that straddle the splits.
        let line = "\u{1F600}".repeat(120);
        let messages: Vec<Message> = (0..200)
            .map(|i| {
                let body = if i % 7 == 0 {
                    format!("```\n{}\n{}\n```", line, "x".repeat(1500))
                } else {
                    format!("{line}\n{}", "y".repeat(3500))
                };
                msg(
                    if i % 3 == 0 { "1" } else { "2" },
                    &format!("2026-06-15T{:02}:{:02}:00+00:00", 10 + i / 60, i % 60),
                    &body,
                )
            })
            .collect();
        let c = render(
            &messages,
            &Names::default(),
            Reader::Staff,
            Notices::default(),
            1000,
        );
        assert!(c.complete);
        assert!(c.posts.len() > 100);
        for post in &c.posts {
            let t = texts(post);
            assert!(!t.is_empty() && t.len() <= DISPLAYS_PER_POST);
            assert!(t.iter().all(|d| !d.is_empty()));
            let total: usize = t.iter().map(|d| utf16_len(d)).sum();
            assert!(total <= POST_BUDGET, "post holds {total} units");
            for d in &t {
                assert_eq!(
                    d.matches(FENCE).count() % 2,
                    0,
                    "unbalanced fence in {d:.80}"
                );
                assert!(
                    d.starts_with("-# ") || d.starts_with("**") || d.starts_with(QUOTE),
                    "a continuation stays inside the quote: {d:.40}"
                );
            }
        }
        // Capped: what fits is shown, and the caller learns the rest isn't.
        let capped = render(
            &messages,
            &Names::default(),
            Reader::Staff,
            Notices::default(),
            5,
        );
        assert_eq!(capped.posts.len(), 5);
        assert!(!capped.complete);
    }

    #[test]
    fn an_empty_history_says_so() {
        let c = staff(&[]);
        assert_eq!(texts(&c.posts[0]), vec!["-# No messages.".to_string()]);
    }
}
