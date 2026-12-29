use super::{Flashcard, anki_html};
use crate::ai::markdown::{code_fence, skip_inline_atom};
use anyhow::{Context, bail};
use std::path::PathBuf;

#[derive(Clone, Copy)]
pub(super) enum Format {
    Anki,
    Obsidian,
}

pub(super) fn read_files(format: Format, paths: Vec<PathBuf>) -> anyhow::Result<Vec<Flashcard>> {
    let mut cards = Vec::new();
    for path in paths {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let input = std::fs::read_to_string(&path)
            .with_context(|| format!("Не удалось прочитать «{name}» как текст UTF-8"))?;
        let input = input.strip_prefix('\u{feff}').unwrap_or(&input);
        match format {
            Format::Anki => {
                cards.extend(read_anki(input).with_context(|| format!("Файл «{name}»"))?);
            }
            Format::Obsidian => cards.extend(read_obsidian(input)),
        }
    }
    Ok(cards)
}

fn read_anki(mut input: &str) -> anyhow::Result<Vec<Flashcard>> {
    let mut separator = b'\t';
    let mut html = true;
    let mut metadata_columns = Vec::new();
    while let Some(header) = input.strip_prefix('#') {
        let (header, rest) = header.split_once('\n').unwrap_or((header, ""));
        let Some((key, value)) = header.trim_end_matches('\r').split_once(':') else {
            break;
        };
        match key.to_ascii_lowercase().as_str() {
            "separator" => {
                separator = match value.trim().to_ascii_lowercase().as_str() {
                    "tab" => b'\t',
                    "comma" | "," => b',',
                    "semicolon" | ";" => b';',
                    "pipe" | "|" => b'|',
                    "colon" | ":" => b':',
                    "space" => b' ',
                    _ if value == "\t" => b'\t',
                    _ if value == " " => b' ',
                    _ => bail!("Неизвестный разделитель Anki «{value}»"),
                };
            }
            "html" => html = !value.trim().eq_ignore_ascii_case("false"),
            "deck column" | "tags column" | "notetype column" | "guid column" => {
                if let Ok(index) = value.trim().parse::<usize>()
                    && let Some(index) = index.checked_sub(1)
                {
                    metadata_columns.push(index);
                }
            }
            "columns" | "tags" | "notetype" | "deck" => {}
            _ => break,
        }
        input = rest;
    }

    let mut reader = csv::ReaderBuilder::new()
        .delimiter(separator)
        .has_headers(false)
        .flexible(true)
        .from_reader(input.as_bytes());
    let mut cards = Vec::new();
    for record in reader.records() {
        let record = record?;
        let mut fields = record
            .iter()
            .enumerate()
            .filter(|(index, _)| !metadata_columns.contains(index))
            .map(|(_, field)| field);
        if let (Some(front), Some(back)) = (fields.next(), fields.next()) {
            if html {
                push_card(
                    &mut cards,
                    &anki_html::to_markdown(front),
                    &anki_html::to_markdown(back),
                    false,
                );
            } else {
                push_card(&mut cards, front, back, false);
            }
        }
    }
    Ok(cards)
}

fn read_obsidian(input: &str) -> Vec<Flashcard> {
    let mut lines = input.lines().peekable();
    if lines.peek().is_some_and(|line| line.trim() == "---") {
        // Skip YAML frontmatter only if it has a closing delimiter.
        let mut frontmatter = lines.clone();
        frontmatter.next();
        if frontmatter.any(|line| matches!(line.trim(), "---" | "...")) {
            lines = frontmatter;
        }
    }

    let mut cards = Vec::new();
    let mut block = Vec::new();
    let mut divider = None;
    let mut fence = None;
    let mut math = None;
    for line in lines {
        if let Some((marker, len)) = fence {
            block.push(line);
            if code_fence(line)
                .is_some_and(|(end, count, rest)| end == marker && count >= len && rest.is_empty())
            {
                fence = None;
            }
            continue;
        }
        if let Some(end) = math {
            block.push(line);
            if line.contains(end) {
                math = None;
            }
            continue;
        }
        if let Some((marker, len, _)) = code_fence(line) {
            fence = Some((marker, len));
            block.push(line);
            continue;
        }

        let (line, scheduling) = line
            .split_once("<!--SR:")
            .map_or((line, false), |(text, _)| (text.trim_end(), true));
        let trimmed = line.trim();
        if trimmed.is_empty() || is_obsidian_boundary(trimmed) {
            finish_block(&mut cards, &mut block, &mut divider);
            continue;
        }

        if let Some((rest, end)) = trimmed
            .strip_prefix("$$")
            .map(|rest| (rest, "$$"))
            .or_else(|| trimmed.strip_prefix("\\[").map(|rest| (rest, "\\]")))
        {
            if !rest.contains(end) {
                math = Some(end);
            }
            block.push(line);
        } else if matches!(trimmed, "?" | "??") && divider.is_none() {
            divider = Some((block.len(), trimmed == "??"));
        } else if divider.is_none()
            && let Some((front, back, reversed)) = inline_card(line)
        {
            block.clear();
            push_card(&mut cards, front, back, reversed);
        } else {
            block.push(line);
        }
        if scheduling {
            finish_block(&mut cards, &mut block, &mut divider);
        }
    }
    finish_block(&mut cards, &mut block, &mut divider);
    cards
}

fn is_obsidian_boundary(line: &str) -> bool {
    line.trim_start_matches('#').starts_with(' ')
        || line.split_whitespace().all(|word| word.starts_with('#'))
        || line.starts_with("<!--")
}

fn finish_block(
    cards: &mut Vec<Flashcard>,
    block: &mut Vec<&str>,
    divider: &mut Option<(usize, bool)>,
) {
    if let Some((index, reversed)) = divider.take() {
        push_card(
            cards,
            &block[..index].join("\n"),
            &block[index..].join("\n"),
            reversed,
        );
    }
    block.clear();
}

fn inline_card(line: &str) -> Option<(&str, &str, bool)> {
    let mut chars = line.char_indices().peekable();
    let mut code_len = 0;
    while let Some((index, c)) = chars.next() {
        match c {
            '\\' | '$' if code_len == 0 => {
                if let Some(end) = skip_inline_atom(line, index) {
                    while chars.next_if(|&(position, _)| position < end).is_some() {}
                } else if c == '\\' {
                    chars.next();
                }
            }
            '`' => {
                let mut count = 1;
                while chars.next_if(|&(_, ch)| ch == '`').is_some() {
                    count += 1;
                }
                if code_len == 0 {
                    code_len = count;
                } else if code_len == count {
                    code_len = 0;
                }
            }
            ':' if code_len == 0 && line[index..].starts_with("::") => {
                let reversed = line[index..].starts_with(":::");
                let front = &line[..index];
                // A cloze token can contain the same delimiter as a Q&A card.
                if front
                    .rsplit_once("{{")
                    .is_some_and(|(_, tail)| !tail.contains("}}"))
                {
                    return None;
                }
                let back = &line[index + if reversed { 3 } else { 2 }..];
                return Some((front, back, reversed));
            }
            _ => {}
        }
    }
    None
}

fn push_card(cards: &mut Vec<Flashcard>, front: &str, back: &str, reversed: bool) {
    let front = front.trim();
    let back = back.trim();
    if front.is_empty() || back.is_empty() {
        return;
    }
    cards.push(Flashcard {
        question: front.to_owned(),
        reference_answer: back.to_owned(),
    });
    if reversed {
        cards.push(Flashcard {
            question: back.to_owned(),
            reference_answer: front.to_owned(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::markdown::{MdBlock, parse_markdown_blocks};

    #[test]
    fn anki_keeps_math_and_html_code_with_quoted_fields() {
        let cards = read_anki(concat!(
            "#separator:tab\n#html:true\n#guid column:1\n#tags column:4\n",
            "guid\tРеши \\(x+1=2\\)\t\"<pre><code class=\"\"language-rust\"\">",
            "x &lt; 2\n\ty &amp;&amp; z</code></pre><script>hidden</script>\"\ttag\n",
        ))
        .unwrap();
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].question, r"Реши \(x+1=2\)");
        assert_eq!(cards[0].reference_answer, "```rust\nx < 2\n\ty && z\n```");
        assert!(matches!(
            parse_markdown_blocks(&cards[0].reference_answer).as_slice(),
            [MdBlock::Code { lang: Some(lang), code }] if lang == "rust" && code.contains("x < 2")
        ));
        assert!(matches!(
            parse_markdown_blocks(&cards[0].question).as_slice(),
            [MdBlock::RichText(markup)] if !markup.contains(r"\(")
        ));
    }

    #[test]
    fn obsidian_preserves_fences_math_and_reversed_cards() {
        let cards = read_obsidian(concat!(
            "---\ntags: [flashcards]\n---\n# Пример\n",
            "Что такое `std::fmt`?::Модуль <!--SR:!2026-01-01,3,200-->\n",
            "День:::Ночь\n\n",
            "Вопрос\n~~~rust\nstd::fmt\n?\n\n~~~\n??\n",
            "$$\nx=1\n$$\n\n",
        ));
        assert_eq!(cards.len(), 5);
        assert_eq!(cards[0].question, "Что такое `std::fmt`?");
        assert_eq!(cards[0].reference_answer, "Модуль");
        assert_eq!(cards[2].question, "Ночь");
        assert_eq!(cards[3].question, "Вопрос\n~~~rust\nstd::fmt\n?\n\n~~~");
        assert_eq!(cards[3].reference_answer, "$$\nx=1\n$$");
        assert_eq!(cards[4].reference_answer, cards[3].question);
        assert_eq!(
            parse_markdown_blocks(&cards[3].reference_answer),
            vec![MdBlock::DisplayMath("x=1".to_owned())],
        );
        assert!(matches!(
            parse_markdown_blocks(&cards[3].question).as_slice(),
            [MdBlock::RichText(_), MdBlock::Code { lang: Some(lang), .. }] if lang == "rust"
        ));
    }

    #[test]
    fn obsidian_ignores_separators_in_math_and_keeps_lone_dollars() {
        let cards = read_obsidian("Цена $100::Ответ\nФормула \\(a::b\\)::Пример\n");
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].question, "Цена $100");
        assert_eq!(cards[1].question, r"Формула \(a::b\)");
    }
}
