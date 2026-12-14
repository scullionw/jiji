use std::cell::RefCell;

use html5ever::tokenizer::{
    states::RawKind, BufferQueue, CharacterTokens, StartTag, TagToken, Token, TokenSink,
    TokenSinkResult, Tokenizer, TokenizerOpts,
};
use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use super::{Blocks, Style};

#[derive(Default)]
struct Paragraph {
    style: Style,
    text: String,
}

impl Paragraph {
    fn start(&mut self, blocks: &mut Blocks, style: Style) {
        blocks.push(self.style, &self.text);
        self.text.clear();
        self.style = style;
    }
}

pub(super) fn markdown(out: &mut Blocks, source: &str) {
    let mut line = Paragraph::default();
    let mut lists = Vec::new();
    let mut quote = 0usize;
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS | Options::ENABLE_STRIKETHROUGH;
    for event in Parser::new_ext(source, options) {
        if out.full() {
            out.truncated = true;
            return;
        }
        match event {
            Event::Start(tag) => match tag {
                Tag::Heading { level, .. } => line.start(
                    out,
                    if level == HeadingLevel::H1 {
                        Style::Title
                    } else {
                        Style::Heading
                    },
                ),
                Tag::CodeBlock(_) => line.start(out, Style::Code),
                Tag::BlockQuote(_) => {
                    quote += 1;
                    line.start(out, Style::Quote);
                }
                Tag::List(start) => lists.push(start),
                Tag::Item => {
                    line.start(out, if quote > 0 { Style::Quote } else { Style::Body });
                    match lists.last_mut() {
                        Some(Some(number)) => {
                            line.text.push_str(&format!("{number}.  "));
                            *number = number.saturating_add(1);
                        }
                        _ => line.text.push_str("•  "),
                    }
                }
                Tag::TableHead => line.start(out, Style::Meta),
                Tag::TableRow => line.start(out, Style::Code),
                Tag::TableCell if !line.text.is_empty() => line.text.push_str("  │  "),
                Tag::Strikethrough => line.text.push_str("~~"),
                _ => {}
            },
            Event::End(tag) => {
                match tag {
                    TagEnd::BlockQuote(_) => quote = quote.saturating_sub(1),
                    TagEnd::List(_) => {
                        lists.pop();
                    }
                    TagEnd::Paragraph
                    | TagEnd::Item
                    | TagEnd::Heading(_)
                    | TagEnd::CodeBlock
                    | TagEnd::TableHead
                    | TagEnd::TableRow => {}
                    TagEnd::Strikethrough => {
                        line.text.push_str("~~");
                        continue;
                    }
                    _ => continue,
                }
                line.start(out, if quote > 0 { Style::Quote } else { Style::Body });
            }
            Event::Text(text)
            | Event::Code(text)
            | Event::InlineMath(text)
            | Event::DisplayMath(text) => line.text.push_str(&text),
            Event::TaskListMarker(done) => line.text.push_str(if done { "☑  " } else { "☐  " }),
            Event::SoftBreak => line.text.push(' '),
            Event::HardBreak => line.text.push('\n'),
            Event::Rule => {
                line.start(out, Style::Body);
                out.push(Style::Meta, "━━━━");
            }
            // Raw HTML and URLs are never interpreted. Keep link labels and image alt text.
            _ => {}
        }
    }
    line.start(out, Style::Body);
}

#[derive(Default)]
struct Html {
    blocks: Blocks,
    p: Paragraph,
    hidden: Vec<String>,
}

struct Sink(RefCell<Html>);

impl TokenSink for Sink {
    type Handle = ();

    fn process_token(&self, token: Token, _line: u64) -> TokenSinkResult<()> {
        let Html { blocks, p, hidden } = &mut *self.0.borrow_mut();
        if blocks.full() {
            blocks.truncated = true;
            return TokenSinkResult::Continue;
        }
        match token {
            CharacterTokens(text) if hidden.is_empty() => {
                if p.style == Style::Code {
                    p.text.push_str(&text);
                } else {
                    for ch in text.chars() {
                        if ch.is_whitespace() {
                            if !p.text.ends_with(' ') {
                                p.text.push(' ');
                            }
                        } else {
                            p.text.push(ch);
                        }
                    }
                }
            }
            TagToken(tag) => {
                let name = tag.name.as_ref();
                let start = tag.kind == StartTag;
                if matches!(
                    name,
                    "script"
                        | "style"
                        | "iframe"
                        | "object"
                        | "template"
                        // HTML permits an omitted </head>. Hide its text-bearing
                        // children individually so the body remains visible.
                        | "title"
                        | "noscript"
                        | "svg"
                ) {
                    if start {
                        hidden.push(name.to_owned());
                        let kind = match name {
                            "script" => RawKind::ScriptData,
                            "style" | "iframe" => RawKind::Rawtext,
                            "title" => RawKind::Rcdata,
                            _ => return TokenSinkResult::Continue,
                        };
                        return TokenSinkResult::RawData(kind);
                    } else if hidden.last().is_some_and(|n| n == name) {
                        hidden.pop();
                    }
                } else if hidden.is_empty() {
                    let style = match name {
                        "h1" => Style::Title,
                        "h2" | "h3" | "h4" | "h5" | "h6" => Style::Heading,
                        "blockquote" => Style::Quote,
                        "pre" => Style::Code,
                        "div" | "p" | "li" | "br" | "tr" | "hr" | "section" | "header"
                        | "footer" | "article" | "main" => Style::Body,
                        "th" | "td" if start && !p.text.is_empty() => {
                            p.text.push_str("  │  ");
                            return TokenSinkResult::Continue;
                        }
                        "img" if start => {
                            if let Some(alt) = tag.attrs.iter().find(|a| &*a.name.local == "alt") {
                                p.text.push_str(&alt.value);
                            }
                            return TokenSinkResult::Continue;
                        }
                        _ => return TokenSinkResult::Continue,
                    };
                    p.start(blocks, if start { style } else { Style::Body });
                    if start && name == "li" {
                        p.text.push_str("•  ");
                    }
                }
            }
            _ => {}
        }
        TokenSinkResult::Continue
    }
}

pub(super) fn html(out: &mut Blocks, source: &str) {
    let input = BufferQueue::default();
    input.push_back(source.into());
    let tok = Tokenizer::new(Sink(RefCell::default()), TokenizerOpts::default());
    let _ = tok.feed(&input);
    tok.end();
    let Html {
        mut p, mut blocks, ..
    } = tok.sink.0.into_inner();
    p.start(&mut blocks, Style::Body);
    *out = blocks;
}
