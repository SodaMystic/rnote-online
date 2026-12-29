use gtk4::glib;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TableAlign {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MdBlock {
    RichText(String),
    Code { lang: Option<String>, code: String },
    DisplayMath(String),
    Table {
        headers: Vec<String>,
        alignments: Vec<TableAlign>,
        rows: Vec<Vec<String>>,
    },
    Quote(String),
    Rule,
}

pub(crate) fn parse_markdown_blocks(input: &str) -> Vec<MdBlock> {
    let mut blocks = Vec::new();
    let mut prose_lines: Vec<&str> = Vec::new();
    let mut quote_lines: Vec<&str> = Vec::new();
    let mut code_lines: Vec<&str> = Vec::new();
    let mut math_lines: Vec<String> = Vec::new();
    let mut fence = None;
    let mut code_lang: Option<String> = None;
    let mut math_close: Option<&'static str> = None;

    let flush_prose = |lines: &mut Vec<&str>, out: &mut Vec<MdBlock>| {
        if lines.is_empty() {
            return;
        }
        let joined = lines.join("\n");
        lines.clear();
        if !joined.trim().is_empty() {
            let trimmed = joined.trim_matches('\n');
            out.push(MdBlock::RichText(render_prose_to_pango(trimmed)));
        }
    };

    let flush_quote = |lines: &mut Vec<&str>, out: &mut Vec<MdBlock>| {
        if lines.is_empty() {
            return;
        }
        let joined = lines.join("\n");
        lines.clear();
        if !joined.trim().is_empty() {
            let trimmed = joined.trim_matches('\n');
            out.push(MdBlock::Quote(render_prose_to_pango(trimmed)));
        }
    };

    let flush_math = |lines: &mut Vec<String>, out: &mut Vec<MdBlock>| {
        let joined = lines.join("\n");
        lines.clear();
        let trimmed = joined.trim();
        if !trimmed.is_empty() {
            out.push(MdBlock::DisplayMath(trimmed.to_owned()));
        }
    };

    let lines: Vec<&str> = input
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed_start = line.trim_start();

        if let Some((marker, len)) = fence {
            if code_fence(line).is_some_and(|(end, count, rest)| {
                end == marker && count >= len && rest.is_empty()
            }) {
                blocks.push(MdBlock::Code {
                    lang: code_lang.take(),
                    code: code_lines.join("\n"),
                });
                code_lines.clear();
                fence = None;
            } else {
                code_lines.push(line);
            }
            i += 1;
            continue;
        }

        if let Some(close_tok) = math_close {
            if let Some(end_pos) = line.find(close_tok) {
                let before = &line[..end_pos];
                if !before.trim().is_empty() {
                    math_lines.push(before.to_owned());
                }
                flush_math(&mut math_lines, &mut blocks);
                math_close = None;
                let after = line[end_pos + close_tok.len()..].trim();
                if !after.is_empty() {
                    prose_lines.push(after);
                }
            } else {
                math_lines.push(line.to_owned());
            }
            i += 1;
            continue;
        }

        if let Some((marker, len, lang_part)) = code_fence(line) {
            flush_prose(&mut prose_lines, &mut blocks);
            flush_quote(&mut quote_lines, &mut blocks);
            code_lang = (!lang_part.is_empty()).then(|| lang_part.to_owned());
            fence = Some((marker, len));
            i += 1;
            continue;
        }

        // Display math blocks: `$$ ... $$` or `\[ ... \]` (single-line or multi-line).
        if let Some((open_tok, close_tok)) = trimmed_start
            .strip_prefix("$$")
            .map(|_| ("$$", "$$"))
            .or_else(|| trimmed_start.strip_prefix("\\[").map(|_| ("\\[", "\\]")))
        {
            flush_prose(&mut prose_lines, &mut blocks);
            flush_quote(&mut quote_lines, &mut blocks);
            let after_open = &trimmed_start[open_tok.len()..];
            if let Some(end_pos) = after_open.find(close_tok) {
                let inner = after_open[..end_pos].trim();
                if !inner.is_empty() {
                    blocks.push(MdBlock::DisplayMath(inner.to_owned()));
                }
                let trailing = after_open[end_pos + close_tok.len()..].trim();
                if !trailing.is_empty() {
                    prose_lines.push(trailing);
                }
            } else {
                if !after_open.trim().is_empty() {
                    math_lines.push(after_open.to_owned());
                }
                math_close = Some(close_tok);
            }
            i += 1;
            continue;
        }

        // Horizontal rules: 3+ `-`, `*`, or `_` with optional spaces.
        if is_horizontal_rule(trimmed_start) {
            flush_prose(&mut prose_lines, &mut blocks);
            flush_quote(&mut quote_lines, &mut blocks);
            blocks.push(MdBlock::Rule);
            i += 1;
            continue;
        }

        // GFM pipe tables: header row followed immediately by delimiter row.
        if i + 1 < lines.len()
            && let Some(raw_headers) = split_table_cells(line)
            && let Some(alignments) = parse_table_delimiter_row(lines[i + 1])
            && raw_headers.len() == alignments.len()
        {
            flush_prose(&mut prose_lines, &mut blocks);
            flush_quote(&mut quote_lines, &mut blocks);
            let col_count = raw_headers.len();
            let headers = raw_headers
                .into_iter()
                .map(|cell| render_inline_to_pango(cell.trim()))
                .collect();
            let mut rows = Vec::new();
            i += 2;
            while i < lines.len() {
                let row_line = lines[i];
                let row_trimmed = row_line.trim_start();
                if row_trimmed.is_empty()
                    || code_fence(row_line).is_some()
                    || row_trimmed.starts_with("$$")
                    || row_trimmed.starts_with("\\[")
                    || row_trimmed.starts_with('>')
                    || is_horizontal_rule(row_trimmed)
                {
                    break;
                }
                let Some(mut raw_cells) = split_table_cells(row_line) else {
                    break;
                };
                raw_cells.truncate(col_count);
                while raw_cells.len() < col_count {
                    raw_cells.push(String::new());
                }
                let rendered_row = raw_cells
                    .into_iter()
                    .map(|cell| render_inline_to_pango(cell.trim()))
                    .collect();
                rows.push(rendered_row);
                i += 1;
            }
            blocks.push(MdBlock::Table {
                headers,
                alignments,
                rows,
            });
            continue;
        }

        // Blockquotes: consecutive lines starting with `>`.
        if let Some(after_gt) = trimmed_start.strip_prefix('>') {
            flush_prose(&mut prose_lines, &mut blocks);
            let content = after_gt.strip_prefix(' ').unwrap_or(after_gt);
            quote_lines.push(content);
            i += 1;
            continue;
        }

        flush_quote(&mut quote_lines, &mut blocks);
        prose_lines.push(line);
        i += 1;
    }

    if fence.is_some() {
        blocks.push(MdBlock::Code {
            lang: code_lang,
            code: code_lines.join("\n"),
        });
    } else if math_close.is_some() {
        flush_math(&mut math_lines, &mut blocks);
    } else {
        flush_quote(&mut quote_lines, &mut blocks);
        flush_prose(&mut prose_lines, &mut blocks);
    }

    blocks
}

fn is_horizontal_rule(s: &str) -> bool {
    let mut marker: Option<u8> = None;
    let mut count = 0usize;
    for b in s.bytes() {
        match b {
            b'-' | b'*' | b'_' => {
                if let Some(m) = marker {
                    if m != b {
                        return false;
                    }
                } else {
                    marker = Some(b);
                }
                count += 1;
            }
            b' ' | b'\t' => {}
            _ => return false,
        }
    }
    count >= 3
}

/// Splits a GFM table row on unescaped `|` delimiters outside inline code and math spans.
/// Returns `None` if the line contains no unescaped table pipe delimiter.
fn split_table_cells(line: &str) -> Option<Vec<String>> {
    let s = line.trim();
    if s.is_empty() {
        return None;
    }

    let bytes = s.as_bytes();
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut saw_pipe = false;
    let mut starts_with_pipe = false;
    let mut ends_with_pipe = false;
    let mut i = 0;

    while i < bytes.len() {
        // Keep inline backtick spans intact (only if properly closed on this line).
        if bytes[i] == b'`' {
            if let Some(end) = s[i + 1..].find('`') {
                let next_i = i + end + 2;
                current.push_str(&s[i..next_i]);
                i = next_i;
                ends_with_pipe = false;
                continue;
            }
            current.push('`');
            i += 1;
            ends_with_pipe = false;
            continue;
        }

        // Keep inline `$...$` and `\(...\)` math spans intact so `$|x|$` never splits cells.
        if bytes[i] == b'$' {
            if let Some((_, end)) = find_inline_dollar_math(&s[i + 1..]) {
                let next_i = i + end + 2;
                current.push_str(&s[i..next_i]);
                i = next_i;
                ends_with_pipe = false;
                continue;
            }
        }
        if bytes[i] == b'\\' && bytes.get(i + 1) == Some(&b'(') {
            if let Some((_, end)) = find_inline_paren_math(&s[i + 2..]) {
                let next_i = i + end + 4;
                current.push_str(&s[i..next_i]);
                i = next_i;
                ends_with_pipe = false;
                continue;
            }
        }

        // Escaped backslash or escaped pipe outside inline atoms.
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'|' {
                current.push('|');
                i += 2;
                ends_with_pipe = false;
                continue;
            }
            if bytes[i + 1] == b'\\' {
                current.push_str("\\\\");
                i += 2;
                ends_with_pipe = false;
                continue;
            }
        }

        if bytes[i] == b'|' {
            if !saw_pipe && current.trim().is_empty() {
                starts_with_pipe = true;
            }
            saw_pipe = true;
            cells.push(std::mem::take(&mut current));
            ends_with_pipe = true;
            i += 1;
            continue;
        }

        let ch = s[i..].chars().next()?;
        current.push(ch);
        i += ch.len_utf8();
        if !ch.is_whitespace() {
            ends_with_pipe = false;
        }
    }

    if !saw_pipe {
        return None;
    }

    cells.push(current);
    if starts_with_pipe && cells.first().is_some_and(|c| c.trim().is_empty()) {
        cells.remove(0);
    }
    if ends_with_pipe && cells.last().is_some_and(|c| c.trim().is_empty()) {
        cells.pop();
    }

    (!cells.is_empty()).then(|| cells.into_iter().map(|c| c.trim().to_owned()).collect())
}

fn parse_table_delimiter_row(line: &str) -> Option<Vec<TableAlign>> {
    let cells = split_table_cells(line)?;
    let mut alignments = Vec::with_capacity(cells.len());
    for cell in cells {
        let trimmed = cell.trim();
        if trimmed.is_empty() {
            return None;
        }
        let (left_colon, rest) = match trimmed.strip_prefix(':') {
            Some(r) => (true, r),
            None => (false, trimmed),
        };
        let (right_colon, mid) = match rest.strip_suffix(':') {
            Some(m) => (true, m),
            None => (false, rest),
        };
        if mid.is_empty() || !mid.bytes().all(|b| b == b'-') {
            return None;
        }
        let align = match (left_colon, right_colon) {
            (true, true) => TableAlign::Center,
            (false, true) => TableAlign::Right,
            _ => TableAlign::Left,
        };
        alignments.push(align);
    }
    (!alignments.is_empty()).then_some(alignments)
}

pub(super) fn code_fence(line: &str) -> Option<(u8, usize, &str)> {
    let line = line.trim_start();
    let marker = *line.as_bytes().first()?;
    if !matches!(marker, b'`' | b'~') {
        return None;
    }
    let count = line.bytes().take_while(|&byte| byte == marker).count();
    (count >= 3).then(|| (marker, count, line[count..].trim()))
}

fn escape_markup(s: &str) -> String {
    glib::markup_escape_text(s).to_string()
}

fn render_prose_to_pango(prose: &str) -> String {
    let mut out = Vec::new();
    for line in prose.split('\n') {
        out.push(render_line_to_pango(line));
    }
    out.join("\n")
}

fn render_line_to_pango(line: &str) -> String {
    let leading_spaces = line.len() - line.trim_start_matches(' ').len();
    let rest = &line[leading_spaces..];

    // Headings: #, ##, ###, ####...
    let hash_count = rest.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hash_count)
        && let Some(content) = rest[hash_count..].strip_prefix(' ')
    {
        let inner = render_inline_to_pango(content.trim_end());
        return match hash_count {
            1 => format!("<span weight='bold' size='x-large'>{inner}</span>"),
            2 => format!("<span weight='bold' size='large'>{inner}</span>"),
            3 => format!("<span weight='bold'>{inner}</span>"),
            _ => format!("<span weight='bold' alpha='85%'>{inner}</span>"),
        };
    }

    // Ordered lists: "1. ", "2. ", ...
    let digit_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_len > 0
        && let Some(after_digits) = rest[digit_len..].strip_prefix(". ")
    {
        let indent = " ".repeat(leading_spaces);
        let num = &rest[..digit_len];
        return format!(
            "{indent}<b>{num}.</b> {}",
            render_inline_to_pango(after_digits)
        );
    }

    // Bullet lists: "- ", "* ", "+ "
    if let Some(content) = rest
        .strip_prefix("- ")
        .or_else(|| rest.strip_prefix("* "))
        .or_else(|| rest.strip_prefix("+ "))
    {
        let indent = " ".repeat(leading_spaces);
        return format!("{indent}• {}", render_inline_to_pango(content));
    }

    render_inline_to_pango(line)
}

fn is_safe_http_url(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://"))
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn is_escaped_at(s: &str, byte_idx: usize) -> bool {
    let mut backslashes = 0usize;
    let bytes = s.as_bytes();
    let mut i = byte_idx;
    while i > 0 && bytes[i - 1] == b'\\' {
        backslashes += 1;
        i -= 1;
    }
    backslashes % 2 == 1
}

/// Attempts to parse inline `$...$` math starting right after the opening `$`.
/// Returns `Some((inner_tex, end_byte_offset_in_after))` if valid Obsidian-style
/// inline math is found (rejecting prices like `$5 and $10`, whitespace-padded
/// spans, and spans immediately followed by a digit or `$`).
fn find_inline_dollar_math(after_open: &str) -> Option<(&str, usize)> {
    // Reject `$$` and leading whitespace after opening `$`.
    let first = after_open.chars().next()?;
    if first == '$' || first.is_whitespace() || first == '\n' {
        return None;
    }
    let bytes = after_open.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\n' || bytes[i] == b'`' {
            return None;
        }
        if bytes[i] == b'$' && !is_escaped_at(after_open, i) {
            if i == 0 {
                return None;
            }
            let inner = &after_open[..i];
            if inner.chars().last().is_some_and(char::is_whitespace) {
                return None;
            }
            let after_close = &after_open[i + 1..];
            if after_close
                .chars()
                .next()
                .is_some_and(|c| c == '$' || c.is_ascii_digit())
            {
                return None;
            }
            return Some((inner, i));
        }
        i += 1;
    }
    None
}

/// Attempts to parse inline `\(...\)` math starting right after `\(`.
fn find_inline_paren_math(after_open: &str) -> Option<(&str, usize)> {
    let bytes = after_open.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' && bytes[i + 1] == b')' && !is_escaped_at(after_open, i) {
            let inner = &after_open[..i];
            if !inner.trim().is_empty() {
                return Some((inner, i));
            }
            return None;
        }
        i += 1;
    }
    None
}

pub(super) fn skip_inline_atom(s: &str, i: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes[i] == b'`' {
        if let Some(end) = s[i + 1..].find('`') {
            return Some(i + end + 2);
        }
        return Some(bytes.len());
    }
    if bytes[i] == b'$' && (i == 0 || !is_escaped_at(s, i)) {
        if let Some((_, end)) = find_inline_dollar_math(&s[i + 1..]) {
            return Some(i + end + 2);
        }
    }
    if bytes[i] == b'\\' && bytes.get(i + 1) == Some(&b'(') && !is_escaped_at(s, i) {
        if let Some((_, end)) = find_inline_paren_math(&s[i + 2..]) {
            return Some(i + end + 4);
        }
    }
    None
}

fn find_closing_double_tilde(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if let Some(next_i) = skip_inline_atom(s, i) {
            i = next_i;
            continue;
        }
        if bytes[i] == b'~' && bytes[i + 1] == b'~' {
            if i > 0 {
                return Some(i);
            }
            return None;
        }
        i += 1;
    }
    None
}

fn find_closing_double_star(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if let Some(next_i) = skip_inline_atom(s, i) {
            i = next_i;
            continue;
        }
        if bytes[i] == b'*' && bytes[i + 1] == b'*' {
            if i > 0 {
                return Some(i);
            }
            return None;
        }
        i += 1;
    }
    None
}

fn find_closing_single_star(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(next_i) = skip_inline_atom(s, i) {
            i = next_i;
            continue;
        }
        if bytes[i] == b'*' {
            let prev_is_ws = s[..i]
                .chars()
                .next_back()
                .is_none_or(char::is_whitespace);
            let next_is_star = bytes.get(i + 1) == Some(&b'*');
            if i > 0 && !prev_is_ws && !next_is_star {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn render_inline_to_pango(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut plain = String::new();
    let mut rest = input;

    let flush_plain = |buf: &mut String, out: &mut String| {
        if !buf.is_empty() {
            out.push_str(&escape_markup(buf));
            buf.clear();
        }
    };

    while !rest.is_empty() {
        // Inline code: `...`
        if let Some(after) = rest.strip_prefix('`') {
            if let Some(end) = after.find('`') {
                if end > 0 {
                    flush_plain(&mut plain, &mut out);
                    out.push_str("<tt>");
                    out.push_str(&escape_markup(&after[..end]));
                    out.push_str("</tt>");
                    rest = &after[end + 1..];
                    continue;
                }
            }
            plain.push('`');
            rest = after;
            continue;
        }

        // Escaped dollar sign: \$ -> literal $
        if let Some(after) = rest.strip_prefix("\\$") {
            plain.push('$');
            rest = after;
            continue;
        }

        // Inline math: \(...\)
        if let Some(after) = rest.strip_prefix("\\(") {
            if let Some((inner, end)) = find_inline_paren_math(after) {
                flush_plain(&mut plain, &mut out);
                out.push_str(&super::latex::latex_inline_to_pango(inner));
                rest = &after[end + 2..];
                continue;
            }
            plain.push_str("\\(");
            rest = after;
            continue;
        }

        // Inline math: $...$ (Obsidian-style, guarded against prices like `$5 and $10`)
        if let Some(after) = rest.strip_prefix('$') {
            if let Some((inner, end)) = find_inline_dollar_math(after) {
                flush_plain(&mut plain, &mut out);
                out.push_str(&super::latex::latex_inline_to_pango(inner));
                rest = &after[end + 1..];
                continue;
            }
            plain.push('$');
            rest = after;
            continue;
        }

        // Strikethrough: ~~...~~
        if let Some(after) = rest.strip_prefix("~~") {
            let starts_ws = after.chars().next().is_none_or(char::is_whitespace);
            if !starts_ws
                && let Some(end) = find_closing_double_tilde(after)
            {
                let inner = &after[..end];
                if !inner.chars().last().is_some_and(char::is_whitespace) {
                    flush_plain(&mut plain, &mut out);
                    out.push_str("<s>");
                    out.push_str(&render_inline_to_pango(inner));
                    out.push_str("</s>");
                    rest = &after[end + 2..];
                    continue;
                }
            }
            plain.push_str("~~");
            rest = after;
            continue;
        }

        // Bold: **...**
        if let Some(after) = rest.strip_prefix("**") {
            let starts_ws = after.chars().next().is_none_or(char::is_whitespace);
            if !starts_ws
                && let Some(end) = find_closing_double_star(after)
            {
                let inner = &after[..end];
                if !inner.chars().last().is_some_and(char::is_whitespace) {
                    flush_plain(&mut plain, &mut out);
                    out.push_str("<b>");
                    out.push_str(&render_inline_to_pango(inner));
                    out.push_str("</b>");
                    rest = &after[end + 2..];
                    continue;
                }
            }
            plain.push_str("**");
            rest = after;
            continue;
        }

        // Italic: *...*
        if let Some(after) = rest.strip_prefix('*') {
            let starts_ws = after.chars().next().is_none_or(char::is_whitespace);
            if !starts_ws
                && let Some(end) = find_closing_single_star(after)
            {
                let inner = &after[..end];
                flush_plain(&mut plain, &mut out);
                out.push_str("<i>");
                out.push_str(&render_inline_to_pango(inner));
                out.push_str("</i>");
                rest = &after[end + 1..];
                continue;
            }
            plain.push('*');
            rest = after;
            continue;
        }

        // Link: [text](https://...)
        if let Some(after_bracket) = rest.strip_prefix('[') {
            if let Some(mid) = after_bracket.find("](") {
                let text = &after_bracket[..mid];
                let after_paren = &after_bracket[mid + 2..];
                if !text.is_empty()
                    && !text.contains('[')
                    && let Some(end) = after_paren.find(')')
                {
                    let url = &after_paren[..end];
                    if is_safe_http_url(url) {
                        flush_plain(&mut plain, &mut out);
                        out.push_str("<a href='");
                        out.push_str(&escape_markup(url));
                        out.push_str("'>");
                        out.push_str(&escape_markup(text));
                        out.push_str("</a>");
                        rest = &after_paren[end + 1..];
                        continue;
                    }
                }
            }
            plain.push('[');
            rest = after_bracket;
            continue;
        }

        let ch = rest.chars().next().unwrap();
        plain.push(ch);
        rest = &rest[ch.len_utf8()..];
    }

    flush_plain(&mut plain, &mut out);
    out
}

/// Validates markup accepted by `GtkLabel::set_markup` (which supports `<a href='...'>`
/// on top of standard Pango markup).
pub(crate) fn is_valid_gtk_label_markup(markup: &str) -> bool {
    let mut normalized = String::with_capacity(markup.len());
    let mut rest = markup;
    while let Some(pos) = rest.find("<a href='") {
        normalized.push_str(&rest[..pos]);
        let after_open = &rest[pos + "<a href='".len()..];
        let Some(quote_end) = after_open.find("'>") else {
            return false;
        };
        let href = &after_open[..quote_end];
        if !href.starts_with("http://") && !href.starts_with("https://") {
            return false;
        }
        normalized.push_str("<span>");
        rest = &after_open[quote_end + 2..];
    }
    normalized.push_str(rest);
    let normalized = normalized.replace("</a>", "</span>");
    gtk4::pango::parse_markup(&normalized, '\0').is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_valid_pango(markup: &str) {
        assert!(
            is_valid_gtk_label_markup(markup),
            "Invalid GTK/Pango markup `{markup}`"
        );
    }

    #[test]
    fn escapes_xml_special_chars() {
        let blocks = parse_markdown_blocks("a < b & c > d \"quoted\" 'single'");
        assert_eq!(blocks.len(), 1);
        let MdBlock::RichText(markup) = &blocks[0] else {
            panic!("expected RichText");
        };
        assert_valid_pango(markup);
        assert!(markup.contains("&lt;"));
        assert!(markup.contains("&amp;"));
        assert!(markup.contains("&gt;"));
        assert!(markup.contains("&quot;"));
    }

    #[test]
    fn handles_closed_and_unclosed_code_fences() {
        let input = "Вступление\n```rust\nfn main() {}\n```\nПосле\n```python\nprint(1)";
        let blocks = parse_markdown_blocks(input);
        assert_eq!(blocks.len(), 4);
        assert!(matches!(&blocks[0], MdBlock::RichText(s) if s == "Вступление"));
        assert_eq!(
            blocks[1],
            MdBlock::Code {
                lang: Some("rust".to_owned()),
                code: "fn main() {}".to_owned(),
            }
        );
        assert!(matches!(&blocks[2], MdBlock::RichText(s) if s == "После"));
        assert_eq!(
            blocks[3],
            MdBlock::Code {
                lang: Some("python".to_owned()),
                code: "print(1)".to_owned(),
            }
        );
    }

    #[test]
    fn formats_headings_lists_inline_and_links() {
        let input = "# Заголовок\n## Подзаголовок\n### Раздел\n- **жирный** и *курсив*\n* `x < y`\nСсылка: [Docs](https://example.com?a=1&b=2) и [bad](javascript:alert(1))";
        let blocks = parse_markdown_blocks(input);
        assert_eq!(blocks.len(), 1);
        let MdBlock::RichText(markup) = &blocks[0] else {
            panic!("expected RichText");
        };
        assert_valid_pango(markup);
        assert!(markup.contains("<span weight='bold' size='x-large'>Заголовок</span>"));
        assert!(markup.contains("<span weight='bold' size='large'>Подзаголовок</span>"));
        assert!(markup.contains("<span weight='bold'>Раздел</span>"));
        assert!(markup.contains("• <b>жирный</b> и <i>курсив</i>"));
        assert!(markup.contains("• <tt>x &lt; y</tt>"));
        assert!(markup.contains("<a href='https://example.com?a=1&amp;b=2'>Docs</a>"));
        assert!(!markup.contains("<a href='javascript:"));
    }

    #[test]
    fn stays_valid_pango_for_half_streamed_markup_and_latex() {
        let samples = [
            "Формула: $a_1 + b_2 = \\frac{1}{2}$ и x * y = z",
            "Начало **незакрытый жирный и `код",
            "Почти *курсив и [ссылка](https://example.com",
            "Кириллица с <тегами> и **жирным *внутри***",
            "Незакрытый math: $x^{2 + \\frac{1}{",
            "Незакрытый paren math: \\(x^{2}",
        ];
        for sample in samples {
            let blocks = parse_markdown_blocks(sample);
            for block in blocks {
                if let MdBlock::RichText(markup) = block {
                    assert_valid_pango(&markup);
                }
            }
        }
    }

    #[test]
    fn parses_display_math_blocks_and_unclosed_streaming() {
        let input = "До\n$$x^2 + 1$$\nМежду\n\\[\n\\frac{a}{b}\n\\]\nПосле\n$$\n\\sum_{i=1}^n i";
        let blocks = parse_markdown_blocks(input);
        assert_eq!(blocks.len(), 6);
        assert!(matches!(&blocks[0], MdBlock::RichText(s) if s == "До"));
        assert_eq!(blocks[1], MdBlock::DisplayMath("x^2 + 1".to_owned()));
        assert!(matches!(&blocks[2], MdBlock::RichText(s) if s == "Между"));
        assert_eq!(blocks[3], MdBlock::DisplayMath(r"\frac{a}{b}".to_owned()));
        assert!(matches!(&blocks[4], MdBlock::RichText(s) if s == "После"));
        assert_eq!(blocks[5], MdBlock::DisplayMath(r"\sum_{i=1}^n i".to_owned()));
    }

    #[test]
    fn parses_inline_math_and_ignores_prices_and_code() {
        let blocks = parse_markdown_blocks(
            r"Euler: $e^{i\pi} + 1 = 0$ and \(x^2\) costs \$100 or $5 and $10, code `$x^2$`",
        );
        assert_eq!(blocks.len(), 1);
        let MdBlock::RichText(markup) = &blocks[0] else {
            panic!("expected RichText");
        };
        assert_valid_pango(markup);
        assert!(markup.contains("<span size='x-small' rise='2800'><i>i</i><i>π</i></span>"));
        assert!(markup.contains("<i>x</i><span size='x-small' rise='2800'>2</span>"));
        assert!(markup.contains("$100"));
        assert!(markup.contains("$5 and $10"));
        assert!(markup.contains("<tt>$x^2$</tt>"));

        let fenced = parse_markdown_blocks("```tex\n$$x^2$$\n```");
        assert_eq!(
            fenced,
            vec![MdBlock::Code {
                lang: Some("tex".to_owned()),
                code: "$$x^2$$".to_owned(),
            }]
        );
    }

    #[test]
    fn parses_gfm_tables_with_alignment_escaped_pipes_and_math() {
        let input = "\
| Формула | Модуль | Значение |
| :--- | :---: | ---: |
| $C_{12}^9$ | $|x|$ | **220** |
| a \\| b | `c|d` |
";
        let blocks = parse_markdown_blocks(input);
        assert_eq!(blocks.len(), 1);
        let MdBlock::Table {
            headers,
            alignments,
            rows,
        } = &blocks[0]
        else {
            panic!("expected Table, got {:?}", blocks[0]);
        };
        assert_eq!(headers.len(), 3);
        assert_eq!(
            alignments,
            &vec![TableAlign::Left, TableAlign::Center, TableAlign::Right]
        );
        assert_eq!(rows.len(), 2);
        for h in headers {
            assert_valid_pango(h);
        }
        for row in rows {
            assert_eq!(row.len(), 3);
            for cell in row {
                assert_valid_pango(cell);
            }
        }
        assert!(rows[0][0].contains("<span size='x-small' rise='-1800'>12</span>"));
        assert!(rows[0][0].contains("<span size='x-small' rise='2800'>9</span>"));
        assert!(rows[0][1].contains('|'));
        assert_eq!(rows[0][2], "<b>220</b>");
        assert_eq!(rows[1][0], "a | b");
        assert_eq!(rows[1][1], "<tt>c|d</tt>");
        assert_eq!(rows[1][2], "");

        // Header and delimiter without outer pipes.
        let bare = "A | B\n--- | ---:\n1 | 2";
        let bare_blocks = parse_markdown_blocks(bare);
        assert_eq!(bare_blocks.len(), 1);
        assert!(matches!(
            &bare_blocks[0],
            MdBlock::Table { alignments, rows, .. }
            if alignments == &[TableAlign::Left, TableAlign::Right] && rows.len() == 1
        ));

        // Escaped norm `\|v\|` inside math stays intact.
        let math_norm = "| Expr | Val |\n| --- | --- |\n| $\\|v\\|$ | 1 |";
        let norm_blocks = parse_markdown_blocks(math_norm);
        assert_eq!(norm_blocks.len(), 1);
        if let MdBlock::Table { rows, .. } = &norm_blocks[0] {
            assert_valid_pango(&rows[0][0]);
            assert_eq!(rows[0].len(), 2);
        } else {
            panic!("expected Table");
        }
    }

    #[test]
    fn parses_blockquotes_rules_strikethrough_h4_and_ordered_lists() {
        let input = "\
#### Подзаголовок 4
1. **Первый** и ~~старый~~ текст
2. Незакрытый ~~стрик

> Цитата с **жирным** и $x^2$
> Вторая строка цитаты

---
* * *
___
После
";
        let blocks = parse_markdown_blocks(input);
        assert_eq!(blocks.len(), 6);

        let MdBlock::RichText(intro) = &blocks[0] else {
            panic!("expected RichText");
        };
        assert_valid_pango(intro);
        assert!(intro.contains("<span weight='bold' alpha='85%'>Подзаголовок 4</span>"));
        assert!(intro.contains("<b>1.</b> <b>Первый</b> и <s>старый</s> текст"));
        assert!(intro.contains("<b>2.</b> Незакрытый ~~стрик"));

        let MdBlock::Quote(quote) = &blocks[1] else {
            panic!("expected Quote");
        };
        assert_valid_pango(quote);
        assert!(quote.contains("Цитата с <b>жирным</b>"));
        assert!(quote.contains("<span size='x-small' rise='2800'>2</span>"));
        assert!(quote.contains("Вторая строка цитаты"));

        assert_eq!(blocks[2], MdBlock::Rule);
        assert_eq!(blocks[3], MdBlock::Rule);
        assert_eq!(blocks[4], MdBlock::Rule);
        assert!(matches!(&blocks[5], MdBlock::RichText(s) if s == "После"));
    }
}
