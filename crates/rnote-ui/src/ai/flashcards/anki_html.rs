use html5ever::local_name;
use html5ever::tokenizer::{
    BufferQueue, CharacterTokens, EndTag, StartTag, Tag, TagToken, Token, TokenSink, TokenSinkResult,
    Tokenizer, states::RawKind,
};
use std::cell::RefCell;

pub(super) fn to_markdown(html: &str) -> String {
    let input = BufferQueue::default();
    input.push_back(html.into());
    let tokenizer = Tokenizer::new(HtmlSink::default(), Default::default());
    let _ = tokenizer.feed(&input);
    tokenizer.end();
    let mut body = tokenizer.sink.0.into_inner();
    body.finish_code();
    body.markdown
}

#[derive(Default)]
struct HtmlSink(RefCell<HtmlBody>);

#[derive(Default)]
struct HtmlBody {
    markdown: String,
    code: Option<Code>,
    ignored: Option<html5ever::LocalName>,
}

struct Code {
    block: bool,
    language: String,
    text: String,
}

impl TokenSink for HtmlSink {
    type Handle = ();

    fn process_token(&self, token: Token, _line: u64) -> TokenSinkResult<()> {
        let mut body = self.0.borrow_mut();
        match token {
            TagToken(tag) => return body.tag(tag),
            CharacterTokens(text) if body.ignored.is_none() => {
                body.push_text(&text.replace('\u{a0}', " "));
            }
            _ => {}
        }
        TokenSinkResult::Continue
    }
}

impl HtmlBody {
    fn push_text(&mut self, text: &str) {
        if let Some(code) = &mut self.code {
            code.text.push_str(text);
        } else {
            self.markdown.push_str(text);
        }
    }

    fn line_break(&mut self) {
        let text = self
            .code
            .as_mut()
            .map_or(&mut self.markdown, |code| &mut code.text);
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
    }

    fn tag(&mut self, tag: Tag) -> TokenSinkResult<()> {
        if let Some(ignored) = &self.ignored {
            if tag.kind == EndTag && &tag.name == ignored {
                self.ignored = None;
            }
            return TokenSinkResult::Continue;
        }
        match (tag.kind, tag.name.as_ref()) {
            (StartTag, "script" | "style") => {
                let kind = if tag.name == local_name!("script") {
                    RawKind::ScriptData
                } else {
                    RawKind::Rawtext
                };
                self.ignored = Some(tag.name);
                return TokenSinkResult::RawData(kind);
            }
            (StartTag, "pre" | "code") => {
                let code = self.code.get_or_insert_with(|| Code {
                    block: tag.name == local_name!("pre"),
                    language: String::new(),
                    text: String::new(),
                });
                if code.language.is_empty()
                    && let Some(language) = tag
                        .attrs
                        .iter()
                        .find(|attribute| attribute.name.local == local_name!("class"))
                        .and_then(|attribute| {
                            attribute
                                .value
                                .split_ascii_whitespace()
                                .find_map(|class| class.strip_prefix("language-"))
                        })
                {
                    code.language = language.to_owned();
                }
            }
            (EndTag, "pre") => self.finish_code(),
            (EndTag, "code") if self.code.as_ref().is_some_and(|code| !code.block) => {
                self.finish_code();
            }
            (StartTag, "br") => self.push_text("\n"),
            (_, "div" | "p" | "blockquote" | "li" | "tr") => self.line_break(),
            (_, "b" | "strong") if self.code.is_none() => self.markdown.push_str("**"),
            (_, "i" | "em") if self.code.is_none() => self.markdown.push('*'),
            _ => {}
        }
        TokenSinkResult::Continue
    }

    fn finish_code(&mut self) {
        let Some(code) = self.code.take() else {
            return;
        };
        let text = code.text.trim_matches('\n');
        if code.block || text.contains(['\n', '`']) {
            let fence_len = text
                .split(|c| c != '`')
                .map(str::len)
                .max()
                .unwrap_or(0)
                .saturating_add(1)
                .max(3);
            let fence = "`".repeat(fence_len);
            self.line_break();
            self.markdown
                .push_str(&format!("{fence}{}\n{text}\n{fence}\n", code.language));
        } else if !text.is_empty() {
            self.markdown.push_str(&format!("`{text}`"));
        }
    }
}
