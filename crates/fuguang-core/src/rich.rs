//! 将浏览器或编辑器剪贴板里的 CF_HTML 片段转换为干净的 Markdown，并提供卡片预览与原生分块解析。

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RichBlock {
    pub kind: String,
    pub prefix: String,
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub mono: bool,
}

#[derive(Clone)]
struct Frame {
    tag: String,
    skip: bool,
    bold: bool,
    italic: bool,
    strike: bool,
    inline_code: bool,
    pre: bool,
    quote: bool,
    href: Option<String>,
    list_ordered: bool,
    list_index: usize,
    is_list: bool,
}

fn parse_header_offset(head: &str, key: &str) -> Option<usize> {
    for line in head.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed
            .get(..key.len())
            .filter(|p| p.eq_ignore_ascii_case(key))
            .map(|_| trimmed[key.len()..].trim())
        {
            return rest.parse::<usize>().ok();
        }
        if trimmed.starts_with('<') {
            break;
        }
    }
    None
}

fn extract_fragment(raw: &[u8]) -> Option<String> {
    let head = String::from_utf8_lossy(&raw[..raw.len().min(2048)]);
    if let (Some(start), Some(end)) = (
        parse_header_offset(&head, "StartFragment:"),
        parse_header_offset(&head, "EndFragment:"),
    ) {
        if start < end && end <= raw.len() {
            return Some(String::from_utf8_lossy(&raw[start..end]).into_owned());
        }
    }
    let full = String::from_utf8_lossy(raw);
    if let (Some(s), Some(e)) = (
        full.find("<!--StartFragment-->"),
        full.find("<!--EndFragment-->"),
    ) {
        let start = s + "<!--StartFragment-->".len();
        if start < e {
            return Some(full[start..e].to_owned());
        }
    }
    let first_tag = full.find('<')?;
    Some(full[first_tag..].to_owned())
}

fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let Some(semi) = after.find(';') else {
            out.push('&');
            rest = after;
            continue;
        };
        if semi > 12 {
            out.push('&');
            rest = after;
            continue;
        }
        let ent = &after[..semi];
        let decoded = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            "mdash" => Some('—'),
            "ndash" => Some('–'),
            "hellip" => Some('…'),
            "ldquo" => Some('“'),
            "rdquo" => Some('”'),
            "lsquo" => Some('‘'),
            "rsquo" => Some('’'),
            _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32)
            }
            _ if ent.starts_with('#') => ent[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        };
        if let Some(ch) = decoded {
            out.push(ch);
            rest = &after[semi + 1..];
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn extract_attr(attrs: &str, name: &str) -> Option<String> {
    let lower = attrs.to_ascii_lowercase();
    let needle = format!("{name}=");
    let mut pos = 0;
    while let Some(idx) = lower[pos..].find(&needle) {
        let abs = pos + idx;
        let prev_ok = abs == 0
            || attrs.as_bytes()[abs - 1].is_ascii_whitespace()
            || attrs.as_bytes()[abs - 1] == b';';
        if !prev_ok {
            pos = abs + needle.len();
            continue;
        }
        let val_start = abs + needle.len();
        let rest = attrs[val_start..].trim_start();
        let raw_val = if let Some(inner) = rest.strip_prefix('"') {
            inner.split('"').next()?
        } else if let Some(inner) = rest.strip_prefix('\'') {
            inner.split('\'').next()?
        } else {
            rest.split_whitespace().next()?
        };
        return Some(decode_entities(raw_val));
    }
    None
}

fn sanitize_link(raw: &str) -> Option<String> {
    let t = raw.trim();
    if (t.starts_with("http://") || t.starts_with("https://"))
        && !t.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        Some(t.to_owned())
    } else {
        None
    }
}

fn parse_inline_style(style: &str) -> (bool, bool, bool) {
    let mut bold = false;
    let mut italic = false;
    let mut strike = false;
    for decl in style.split(';') {
        let Some((k, v)) = decl.split_once(':') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().to_ascii_lowercase();
        match key.as_str() {
            "font-weight" => {
                if val.contains("bold") || val.contains("bolder") {
                    bold = true;
                } else if let Ok(n) = val.parse::<u32>() {
                    if n >= 600 {
                        bold = true;
                    }
                }
            }
            "font-style" => {
                if val.contains("italic") || val.contains("oblique") {
                    italic = true;
                }
            }
            "text-decoration" | "text-decoration-line" => {
                if val.contains("line-through") {
                    strike = true;
                }
            }
            _ => {}
        }
    }
    (bold, italic, strike)
}

fn ensure_newline(out: &mut String, count: usize) {
    let trimmed = out.trim_end_matches([' ', '\t']);
    let len = trimmed.len();
    out.truncate(len);
    if out.is_empty() {
        return;
    }
    let existing = out.chars().rev().take_while(|&c| c == '\n').count();
    for _ in existing..count {
        out.push('\n');
    }
}

fn push_line_prefix(out: &mut String, quote_depth: usize) {
    if quote_depth > 0 && (out.is_empty() || out.ends_with('\n')) {
        for _ in 0..quote_depth {
            out.push_str("> ");
        }
    }
}

fn collapse_markdown(raw: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut in_fence = false;
    let mut blank_run = 0;
    for line in raw.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            blank_run = 0;
            lines.push(line.to_owned());
            continue;
        }
        if in_fence {
            lines.push(line.to_owned());
            continue;
        }
        let cleaned = line.trim_end();
        if cleaned.is_empty() || cleaned == ">" {
            blank_run += 1;
            if blank_run <= 1 && !lines.is_empty() {
                lines.push(String::new());
            }
        } else {
            blank_run = 0;
            lines.push(cleaned.to_owned());
        }
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n").trim().to_owned()
}

/// 将 Windows CF_HTML 片段转换为干净的 Markdown 文本。
pub fn html_fragment_to_markdown(raw: &[u8]) -> Option<String> {
    let html = extract_fragment(raw)?;
    let mut out = String::new();
    let mut stack: Vec<Frame> = Vec::new();
    let mut i = 0;
    let bytes = html.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'<' {
            // 跳过 HTML 注释
            if html[i..].starts_with("<!--") {
                if let Some(end) = html[i + 4..].find("-->") {
                    i += 4 + end + 3;
                    continue;
                } else {
                    break;
                }
            }
            let Some(gt_rel) = html[i..].find('>') else {
                break;
            };
            let tag_body = html[i + 1..i + gt_rel].trim();
            i += gt_rel + 1;
            if tag_body.is_empty() || tag_body.starts_with('!') || tag_body.starts_with('?') {
                continue;
            }
            let is_close = tag_body.starts_with('/');
            let self_close = tag_body.ends_with('/');
            let inner = tag_body
                .trim_start_matches('/')
                .trim_end_matches('/')
                .trim();
            let split_at = inner
                .find(|c: char| c.is_ascii_whitespace() || c == '/')
                .unwrap_or(inner.len());
            let tag = inner[..split_at].to_ascii_lowercase();
            let attrs = inner[split_at..].trim();

            if is_close {
                if let Some(pos) = stack.iter().rposition(|f| f.tag == tag) {
                    let frame = stack.remove(pos);
                    if frame.skip {
                        continue;
                    }
                    if frame.pre {
                        ensure_newline(&mut out, 1);
                        out.push_str("```\n\n");
                        continue;
                    }
                    if frame.inline_code {
                        out.push('`');
                    }
                    if frame.strike {
                        out.push_str("~~");
                    }
                    if frame.italic {
                        out.push('*');
                    }
                    if frame.bold {
                        out.push_str("**");
                    }
                    if let Some(href) = frame.href {
                        out.push_str(&format!("]({href})"));
                    }
                    if matches!(
                        tag.as_str(),
                        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "p" | "blockquote" | "ul" | "ol"
                    ) {
                        ensure_newline(&mut out, 2);
                    } else if matches!(tag.as_str(), "div" | "li" | "tr") {
                        ensure_newline(&mut out, 1);
                    }
                }
                continue;
            }

            let skipping = stack.iter().any(|f| f.skip);
            let skip = matches!(tag.as_str(), "script" | "style" | "noscript" | "svg" | "head");
            if skipping || skip {
                if !self_close {
                    stack.push(Frame {
                        tag,
                        skip: true,
                        bold: false,
                        italic: false,
                        strike: false,
                        inline_code: false,
                        pre: false,
                        quote: false,
                        href: None,
                        list_ordered: false,
                        list_index: 0,
                        is_list: false,
                    });
                }
                continue;
            }

            let in_pre = stack.iter().any(|f| f.pre);
            let quote_depth = stack.iter().filter(|f| f.quote).count();
            match tag.as_str() {
                "br" => {
                    if in_pre {
                        out.push('\n');
                    } else {
                        out.push('\n');
                        push_line_prefix(&mut out, quote_depth);
                    }
                    continue;
                }
                "hr" => {
                    ensure_newline(&mut out, 2);
                    out.push_str("---\n\n");
                    continue;
                }
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                    ensure_newline(&mut out, 2);
                    push_line_prefix(&mut out, quote_depth);
                    let level = tag[1..].parse::<usize>().unwrap_or(1).clamp(1, 6);
                    for _ in 0..level {
                        out.push('#');
                    }
                    out.push(' ');
                }
                "p" => {
                    ensure_newline(&mut out, 2);
                    push_line_prefix(&mut out, quote_depth);
                }
                "div" | "tr" => {
                    ensure_newline(&mut out, 1);
                    push_line_prefix(&mut out, quote_depth);
                }
                "li" => {
                    ensure_newline(&mut out, 1);
                    push_line_prefix(&mut out, quote_depth);
                    let bullet = if let Some(list) = stack.iter_mut().rev().find(|f| f.is_list) {
                        if list.list_ordered {
                            list.list_index += 1;
                            format!("{}. ", list.list_index)
                        } else {
                            "- ".into()
                        }
                    } else {
                        "- ".into()
                    };
                    out.push_str(&bullet);
                }
                "ul" | "ol" => {
                    ensure_newline(&mut out, 1);
                }
                "blockquote" => {
                    ensure_newline(&mut out, 2);
                }
                "pre" => {
                    ensure_newline(&mut out, 2);
                    out.push_str("```\n");
                }
                _ => {}
            }

            if self_close {
                continue;
            }

            let (css_b, css_i, css_s) = extract_attr(attrs, "style")
                .map(|st| parse_inline_style(&st))
                .unwrap_or((false, false, false));
            let is_pre = tag == "pre";
            let is_inline_code = tag == "code" && !in_pre && !is_pre;
            let bold = !in_pre && !is_inline_code && (matches!(tag.as_str(), "strong" | "b") || css_b);
            let italic = !in_pre && !is_inline_code && (matches!(tag.as_str(), "em" | "i") || css_i);
            let strike =
                !in_pre && !is_inline_code && (matches!(tag.as_str(), "del" | "s" | "strike") || css_s);
            let href = if tag == "a" && !in_pre {
                extract_attr(attrs, "href").and_then(|u| sanitize_link(&u))
            } else {
                None
            };

            if href.is_some() {
                push_line_prefix(&mut out, quote_depth);
                out.push('[');
            }
            if bold {
                push_line_prefix(&mut out, quote_depth);
                out.push_str("**");
            }
            if italic {
                push_line_prefix(&mut out, quote_depth);
                out.push('*');
            }
            if strike {
                push_line_prefix(&mut out, quote_depth);
                out.push_str("~~");
            }
            if is_inline_code {
                push_line_prefix(&mut out, quote_depth);
                out.push('`');
            }

            stack.push(Frame {
                tag: tag.clone(),
                skip: false,
                bold,
                italic,
                strike,
                inline_code: is_inline_code,
                pre: is_pre,
                quote: tag == "blockquote",
                href,
                list_ordered: tag == "ol",
                list_index: 0,
                is_list: tag == "ul" || tag == "ol",
            });
        } else {
            let next_lt = html[i..].find('<').map(|rel| i + rel).unwrap_or(html.len());
            let chunk = &html[i..next_lt];
            i = next_lt;
            if stack.iter().any(|f| f.skip) {
                continue;
            }
            let decoded = decode_entities(chunk);
            let in_pre = stack.iter().any(|f| f.pre);
            let quote_depth = stack.iter().filter(|f| f.quote).count();
            if in_pre {
                out.push_str(&decoded.replace("\r\n", "\n").replace('\r', "\n"));
            } else {
                let mut prev_ws = out.is_empty() || out.ends_with([' ', '\n', '\t']);
                for ch in decoded.chars() {
                    if ch.is_whitespace() {
                        if !prev_ws {
                            out.push(' ');
                            prev_ws = true;
                        }
                    } else {
                        push_line_prefix(&mut out, quote_depth);
                        out.push(ch);
                        prev_ws = false;
                    }
                }
            }
        }
    }

    // 收尾未显式闭合的内联标记，避免残余星号或反引号破坏展示。
    while let Some(frame) = stack.pop() {
        if frame.skip {
            continue;
        }
        if frame.pre {
            ensure_newline(&mut out, 1);
            out.push_str("```");
        }
        if frame.inline_code {
            out.push('`');
        }
        if frame.strike {
            out.push_str("~~");
        }
        if frame.italic {
            out.push('*');
        }
        if frame.bold {
            out.push_str("**");
        }
        if let Some(href) = frame.href {
            out.push_str(&format!("]({href})"));
        }
    }

    let md = collapse_markdown(&out);
    if md.is_empty() {
        None
    } else {
        Some(md)
    }
}

/// 判断文本是否包含实际的 Markdown 排版样式（用于决定是否用富文本样式块渲染）。
pub fn has_markdown_styling(md: &str) -> bool {
    let mut in_fence = false;
    for line in md.lines() {
        let t = line.trim_start();
        if t.starts_with("```") {
            return true;
        }
        if in_fence {
            continue;
        }
        if t.starts_with('#') {
            let hashes = t.chars().take_while(|&c| c == '#').count();
            if (1..=6).contains(&hashes) && t.chars().nth(hashes) == Some(' ') {
                return true;
            }
        }
        if t.starts_with("> ") || t.starts_with("- ") || t.starts_with("* ") {
            return true;
        }
        if let Some((num, rest)) = t.split_once(". ") {
            if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) && !rest.is_empty() {
                return true;
            }
        }
        if t.contains("**") || t.contains("~~") || t.contains('`') || t.contains("](http") {
            return true;
        }
        if has_inline_italic(t) {
            return true;
        }
        in_fence = false;
    }
    false
}

fn has_inline_italic(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut start = None;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'*' {
            let prev_star = i > 0 && bytes[i - 1] == b'*';
            let next_star = i + 1 < bytes.len() && bytes[i + 1] == b'*';
            if !prev_star && !next_star {
                if let Some(st) = start {
                    if i > st + 1 {
                        return true;
                    }
                    start = None;
                } else {
                    start = Some(i);
                }
            }
        }
    }
    false
}

/// 去除 Markdown 行内修饰符，返回干净可读文本及其主样式标记。
fn strip_inline_md(input: &str) -> (String, bool, bool, bool) {
    let trimmed = input.trim();
    let full_bold = trimmed.starts_with("**") && trimmed.ends_with("**") && trimmed.len() > 4;
    let full_italic = !full_bold
        && trimmed.starts_with('*')
        && trimmed.ends_with('*')
        && trimmed.len() > 2
        && !trimmed.starts_with("**");
    let full_mono = trimmed.starts_with('`') && trimmed.ends_with('`') && trimmed.len() > 2;

    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        // [label](https://...) -> label
        if chars[i] == '[' {
            if let Some(close_br) = chars[i + 1..].iter().position(|&c| c == ']') {
                let close_idx = i + 1 + close_br;
                if close_idx + 1 < chars.len() && chars[close_idx + 1] == '(' {
                    if let Some(close_pa) = chars[close_idx + 2..].iter().position(|&c| c == ')') {
                        let url: String = chars[close_idx + 2..close_idx + 2 + close_pa]
                            .iter()
                            .collect();
                        if url.starts_with("http://") || url.starts_with("https://") {
                            for &c in &chars[i + 1..close_idx] {
                                out.push(c);
                            }
                            i = close_idx + 2 + close_pa + 1;
                            continue;
                        }
                    }
                }
            }
        }
        if i + 1 < chars.len() && chars[i] == '*' && chars[i + 1] == '*' {
            i += 2;
            continue;
        }
        if i + 1 < chars.len() && chars[i] == '~' && chars[i + 1] == '~' {
            i += 2;
            continue;
        }
        if chars[i] == '`' {
            i += 1;
            continue;
        }
        if chars[i] == '*' {
            let next_space = i + 1 < chars.len() && chars[i + 1].is_whitespace();
            if !next_space {
                i += 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    (out, full_bold, full_italic, full_mono)
}

/// 生成列表卡片静息态的干净预览：拆分首行标题并去掉原始 Markdown 符号噪音。
pub fn card_preview(content: &str) -> (String, String) {
    let mut heading = String::new();
    let mut body_lines: Vec<String> = Vec::new();
    let mut in_fence = false;
    for line in content.lines() {
        let t = line.trim_start();
        if t.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            body_lines.push(line.to_owned());
            continue;
        }
        if t.is_empty() {
            continue;
        }
        if heading.is_empty() && body_lines.is_empty() && t.starts_with('#') {
            let hashes = t.chars().take_while(|&c| c == '#').count();
            if (1..=6).contains(&hashes) && t.chars().nth(hashes) == Some(' ') {
                let (h, ..) = strip_inline_md(t[hashes + 1..].trim());
                heading = h;
                continue;
            }
        }
        if t.starts_with('#') {
            let hashes = t.chars().take_while(|&c| c == '#').count();
            if (1..=6).contains(&hashes) && t.chars().nth(hashes) == Some(' ') {
                let (h, ..) = strip_inline_md(t[hashes + 1..].trim());
                body_lines.push(h);
                continue;
            }
        }
        if let Some(q) = t.strip_prefix("> ") {
            let (clean, ..) = strip_inline_md(q);
            body_lines.push(format!("「{clean}」"));
        } else if let Some(item) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
            let (clean, ..) = strip_inline_md(item);
            body_lines.push(format!("• {clean}"));
        } else {
            let (clean, ..) = strip_inline_md(t);
            body_lines.push(clean);
        }
    }
    (heading, body_lines.join("\n"))
}

/// 将 Markdown 解析为适合 Slint 原生排版渲染的只读可选中区块列表。
pub fn parse_rich_blocks(content: &str) -> Vec<RichBlock> {
    let mut blocks = Vec::new();
    let mut in_fence = false;
    let mut code_buf: Vec<String> = Vec::new();
    for line in content.lines() {
        let t = line.trim_start();
        if t.starts_with("```") {
            if in_fence {
                blocks.push(RichBlock {
                    kind: "code".into(),
                    prefix: String::new(),
                    text: code_buf.join("\n"),
                    bold: false,
                    italic: false,
                    mono: true,
                });
                code_buf.clear();
                in_fence = false;
            } else {
                in_fence = true;
            }
            continue;
        }
        if in_fence {
            code_buf.push(line.to_owned());
            continue;
        }
        if t.is_empty() {
            continue;
        }
        if t.starts_with('#') {
            let hashes = t.chars().take_while(|&c| c == '#').count();
            if (1..=6).contains(&hashes) && t.chars().nth(hashes) == Some(' ') {
                let kind = match hashes {
                    1 => "h1",
                    2 => "h2",
                    _ => "h3",
                };
                let (clean, ..) = strip_inline_md(t[hashes + 1..].trim());
                blocks.push(RichBlock {
                    kind: kind.into(),
                    prefix: String::new(),
                    text: clean,
                    bold: true,
                    italic: false,
                    mono: false,
                });
                continue;
            }
        }
        if let Some(q) = t.strip_prefix("> ") {
            let (clean, bold, _, mono) = strip_inline_md(q);
            blocks.push(RichBlock {
                kind: "quote".into(),
                prefix: String::new(),
                text: clean,
                bold,
                italic: true,
                mono,
            });
            continue;
        }
        if let Some(item) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
            let (clean, bold, italic, mono) = strip_inline_md(item);
            blocks.push(RichBlock {
                kind: "list".into(),
                prefix: "•".into(),
                text: clean,
                bold,
                italic,
                mono,
            });
            continue;
        }
        if let Some((num, rest)) = t.split_once(". ") {
            if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
                let (clean, bold, italic, mono) = strip_inline_md(rest);
                blocks.push(RichBlock {
                    kind: "list".into(),
                    prefix: format!("{num}."),
                    text: clean,
                    bold,
                    italic,
                    mono,
                });
                continue;
            }
        }
        let (clean, bold, italic, mono) = strip_inline_md(t);
        blocks.push(RichBlock {
            kind: "p".into(),
            prefix: String::new(),
            text: clean,
            bold,
            italic,
            mono,
        });
    }
    if in_fence && !code_buf.is_empty() {
        blocks.push(RichBlock {
            kind: "code".into(),
            prefix: String::new(),
            text: code_buf.join("\n"),
            bold: false,
            italic: false,
            mono: true,
        });
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_cf_html_preserving_styles_and_stripping_scripts() {
        let cf = b"Version:0.9\r\nSourceURL:https://example.com/doc\r\n<html><body><!--StartFragment--><h1>Title &amp; Intro</h1><script>alert(1)</script><p>Read <strong>bold</strong>, <em>italic</em>, <span style=\"font-weight:700\">heavy</span>, <code>x()</code>, and <a href=\"https://rust-lang.org\">Rust</a>.</p><blockquote>Quoted line</blockquote><ul><li>First</li><li>Second</li></ul><pre><code>let a = 1;\nlet b = 2;</code></pre><!--EndFragment--></body></html>";
        let md = html_fragment_to_markdown(cf).expect("expected markdown");
        assert!(md.contains("# Title & Intro"), "got: {md}");
        assert!(!md.contains("alert(1)"), "script leaked: {md}");
        assert!(md.contains("**bold**"));
        assert!(md.contains("*italic*"));
        assert!(md.contains("**heavy**"));
        assert!(md.contains("`x()`"));
        assert!(md.contains("[Rust](https://rust-lang.org)"));
        assert!(md.contains("> Quoted line"));
        assert!(md.contains("- First"));
        assert!(md.contains("```\nlet a = 1;\nlet b = 2;\n```"));
        assert!(has_markdown_styling(&md));
    }

    #[test]
    fn plain_html_is_not_flagged_as_styled() {
        let cf = b"<!--StartFragment--><p>Just plain text here.</p><!--EndFragment-->";
        let md = html_fragment_to_markdown(cf).unwrap();
        assert_eq!(md, "Just plain text here.");
        assert!(!has_markdown_styling(&md));
    }

    #[test]
    fn card_preview_and_blocks_work_cleanly() {
        let md = "# 标题\n\n这是**重点**和[链接](https://example.com)\n\n> 一句引用\n- 项目一\n\n```\nfn main() {}\n```";
        let (h, p) = card_preview(md);
        assert_eq!(h, "标题");
        assert!(p.contains("这是重点和链接"));
        assert!(p.contains("「一句引用」"));
        assert!(p.contains("• 项目一"));
        assert!(!p.contains("**"));

        let blocks = parse_rich_blocks(md);
        assert_eq!(blocks[0].kind, "h1");
        assert_eq!(blocks[0].text, "标题");
        assert!(blocks.iter().any(|b| b.kind == "quote" && b.italic));
        assert!(blocks.iter().any(|b| b.kind == "list" && b.prefix == "•"));
        assert!(blocks.iter().any(|b| b.kind == "code" && b.mono && b.text == "fn main() {}"));
    }
}
