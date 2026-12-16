use std::ops::Range;

use pulldown_cmark::{CodeBlockKind, CowStr, Event, LinkType, Options, Parser, Tag, TagEnd, html};
use pulldown_latex::{
    Parser as LatexParser, RenderConfig, Storage, config::DisplayMode, mathml::push_mathml,
};

use crate::line_source::FileLines;
use crate::syntax_highlight::{code_style, color_to_css, highlight_to_html, syntax_for_lang_token};

pub(crate) fn is_markdown_path(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ["md", "markdown", "mdown", "mkd", "mkdn"]
                .iter()
                .any(|candidate| extension.eq_ignore_ascii_case(candidate))
        })
}

/// Render agent/assistant markdown to HTML.
///
/// - GFM extensions: tables, strikethrough, task lists, footnotes.
/// - Raw HTML in the source is downgraded to escaped text to prevent XSS.
/// - **Link/Image URLs are scheme-filtered**: only `http`, `https`, `mailto`,
///   and relative/anchor targets survive. A link with a disallowed scheme
///   (`javascript:`, `data:`, …) is unwrapped to its plain text; a disallowed
///   image is dropped to its alt text. This runs in the shared render path so
///   every consumer (chat, code-intel hover) is protected — RA hover docs can
///   carry `[x](javascript:…)` or `data:`/remote image beacons.
/// - **Bare `http(s)://` URLs in plain text are autolinked** (pulldown-cmark
///   has no GFM autolink extension). This runs at the event level, so text
///   inside code blocks, inline code, existing links, and image alt text is
///   never rewritten. Trailing punctuation is excluded per the GFM autolink
///   rules (a closing `)`/`]`/`}` is kept only while balanced in the URL).
/// - Fenced code blocks are wrapped in `.md-code-block` with a language label
///   and a copy button; the inner `<code>` body is pre-tokenized by syntect
///   into colored `<span>`s emitted directly into the HTML, so no client-side
///   DOM mutation is needed.
/// - **LaTeX math is rendered to MathML**: `\(…\)` inline, `\[…\]` and `$$…$$`
///   as display. See [`rewrite_math_delimiters`] for which delimiters are
///   honored and why a lone `$` is not.
pub fn render_markdown(input: &str) -> String {
    render_markdown_with_tokens(input, &[])
}

/// A typed inline fragment (a member mention, a post link) carried through
/// markdown as a placeholder from [`inline_token_placeholder`].
pub struct InlineToken {
    /// Trusted markup emitted where the placeholder sits in prose.
    pub html: String,
    /// Plain text used in every non-prose context: code, link text, image
    /// alt text, URLs, titles, math, and footnote labels.
    pub text: String,
}

const TOKEN_OPEN: char = '\u{E000}';
const TOKEN_CLOSE: char = '\u{E001}';

/// Placeholder for `tokens[index]`. Callers must strip the private-use marker
/// characters from untrusted text so only real placeholders reach the parser.
pub fn inline_token_placeholder(index: usize) -> String {
    format!("{TOKEN_OPEN}{index}{TOKEN_CLOSE}")
}

/// Remove placeholder marker characters from untrusted text.
pub fn strip_token_markers(text: &str) -> String {
    text.replace([TOKEN_OPEN, TOKEN_CLOSE], "")
}

enum TokenPiece {
    Text(String),
    Token(usize),
}

fn split_tokens(text: &str, count: usize) -> Vec<TokenPiece> {
    let mut pieces = Vec::new();
    let mut rest = text;
    let push_text = |pieces: &mut Vec<TokenPiece>, chunk: &str| {
        let chunk = chunk.replace(TOKEN_CLOSE, "");
        if !chunk.is_empty() {
            pieces.push(TokenPiece::Text(chunk));
        }
    };
    while let Some(open) = rest.find(TOKEN_OPEN) {
        push_text(&mut pieces, &rest[..open]);
        let after = &rest[open + TOKEN_OPEN.len_utf8()..];
        let token = after.find(TOKEN_CLOSE).and_then(|close| {
            after[..close]
                .parse::<usize>()
                .ok()
                .filter(|index| *index < count)
                .map(|index| (index, close))
        });
        match token {
            Some((index, close)) => {
                pieces.push(TokenPiece::Token(index));
                rest = &after[close + TOKEN_CLOSE.len_utf8()..];
            }
            // A stray marker is dropped; the text after it stays literal.
            None => rest = after,
        }
    }
    push_text(&mut pieces, rest);
    pieces
}

fn plain_tokens<'a>(text: CowStr<'a>, tokens: &[InlineToken]) -> CowStr<'a> {
    if tokens.is_empty() || !text.contains([TOKEN_OPEN, TOKEN_CLOSE]) {
        return text;
    }
    let mut out = String::with_capacity(text.len());
    for piece in split_tokens(&text, tokens.len()) {
        match piece {
            TokenPiece::Text(chunk) => out.push_str(&chunk),
            TokenPiece::Token(index) => out.push_str(&tokens[index].text),
        }
    }
    CowStr::Boxed(out.into_boxed_str())
}

/// [`render_markdown`] with typed inline tokens. Substitution happens on parser
/// events, never on the rendered HTML, so a placeholder inside an attribute,
/// code, or another link can only ever become escaped plain text.
pub fn render_markdown_with_tokens(input: &str, tokens: &[InlineToken]) -> String {
    render_markdown_with_images(input, tokens, MarkdownImages::Render(None))
}

pub fn render_markdown_without_images(input: &str) -> String {
    render_markdown_with_images(input, &[], MarkdownImages::TextOnly)
}

pub fn render_chat_markdown(input: &str, images: &[protocol::InlineChatImage]) -> String {
    render_markdown_with_images(input, &[], MarkdownImages::Render(Some(images)))
}

#[derive(Clone, Copy)]
enum MarkdownImages<'a> {
    Render(Option<&'a [protocol::InlineChatImage]>),
    TextOnly,
    Reference,
}

fn render_markdown_with_images(
    input: &str,
    tokens: &[InlineToken],
    images: MarkdownImages<'_>,
) -> String {
    let _diagnostic = crate::perf::UiSpan::new(
        crate::perf::UiOperation::Markdown,
        input.len(),
        tokens.len(),
    );
    let (source, options) = markdown_source(input);
    render_html(&source, options, tokens, images, None)
}

fn markdown_source(input: &str) -> (String, Options) {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    options.insert(Options::ENABLE_FOOTNOTES);

    // Math delimiters are normalized against the plain-CommonMark reading of
    // the input, then the result is parsed again with the math extension on.
    let source = rewrite_math_delimiters(input, options);
    let mut math_options = options;
    math_options.insert(Options::ENABLE_MATH);

    (source, math_options)
}

fn render_html(
    source: &str,
    options: Options,
    tokens: &[InlineToken],
    images: MarkdownImages<'_>,
    review: Option<&mut SourceMap<'_>>,
) -> String {
    let parser = Parser::new_ext(source, options).into_offset_iter();
    let coordinates = review.as_ref().map(|map| (map.lines.clone(), map.origin));

    let inline_images = match images {
        MarkdownImages::Render(inline_images) => inline_images,
        MarkdownImages::TextOnly | MarkdownImages::Reference => None,
    };
    let mut in_code = None;
    // Stacks tracking whether the enclosing link / image was suppressed (unsafe
    // URL), so the matching `End` is dropped too. CommonMark allows an image
    // inside a link, so these must be depth stacks, not single flags.
    let mut link_suppressed: Vec<bool> = Vec::new();
    let mut image_rendering: Vec<Result<(), Option<String>>> = Vec::new();
    let mut sanitize = |ev, range: &Range<usize>| match ev {
        Event::Start(Tag::CodeBlock(kind)) => {
            let code_location = coordinates.as_ref().map(|(lines, origin)| {
                let first = lines.line_for_byte(range.start as u32)
                    + 1
                    + usize::from(matches!(kind, CodeBlockKind::Fenced(_)));
                (first as u32, *origin)
            });
            let lang = match kind {
                CodeBlockKind::Fenced(l) => plain_tokens(l, tokens).to_string(),
                CodeBlockKind::Indented => String::new(),
            };
            in_code = Some((lang, String::new(), code_location));
            None
        }
        Event::End(TagEnd::CodeBlock) => in_code.take().map(|(lang, code, location)| {
            Event::Html(CowStr::Boxed(
                build_code_block(&lang, &code, location).into_boxed_str(),
            ))
        }),
        Event::Text(t) if in_code.is_some() => {
            if let Some((_, code, _)) = in_code.as_mut() {
                code.push_str(&plain_tokens(t, tokens));
            }
            None
        }
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            title,
            id,
        }) => {
            let dest_url = plain_tokens(dest_url, tokens);
            let title = plain_tokens(title, tokens);
            if is_safe_url(&dest_url) {
                link_suppressed.push(false);
                Some(Event::Start(Tag::Link {
                    link_type,
                    dest_url,
                    title,
                    id,
                }))
            } else {
                // Drop the <a> wrapper; the inner text still flows through as
                // plain text.
                link_suppressed.push(true);
                None
            }
        }
        Event::End(TagEnd::Link) => {
            if link_suppressed.pop().unwrap_or(false) {
                None
            } else {
                Some(Event::End(TagEnd::Link))
            }
        }
        // Opening a patch must not contact hosts named by the author.
        // Show the exact destination alongside the alt text, including
        // when only the destination changed.
        Event::Start(Tag::Image { dest_url, .. })
            if matches!(images, MarkdownImages::Reference) =>
        {
            Some(Event::InlineHtml(
                format!(
                    r#"<code class="md-image-ref">{}</code> "#,
                    escape_html(&dest_url)
                )
                .into(),
            ))
        }
        Event::End(TagEnd::Image) if matches!(images, MarkdownImages::Reference) => None,
        Event::Start(Tag::Image {
            link_type,
            dest_url,
            title,
            id,
        }) => {
            let dest_url = plain_tokens(dest_url, tokens);
            let title = plain_tokens(title, tokens);
            let source = if dest_url.starts_with(protocol::INLINE_CHAT_IMAGE_SCHEME) {
                protocol::InlineChatImage::resolve_source(inline_images, &dest_url)
                    .map(CowStr::from)
            } else if matches!(images, MarkdownImages::Render(_)) && is_safe_url(&dest_url) {
                Ok(dest_url)
            } else {
                Err(None)
            };
            match source {
                Ok(dest_url) => {
                    image_rendering.push(Ok(()));
                    Some(Event::Start(Tag::Image {
                        link_type,
                        dest_url,
                        title,
                        id,
                    }))
                }
                Err(error) => {
                    image_rendering.push(Err(error));
                    None
                }
            }
        }
        Event::End(TagEnd::Image) => match image_rendering.pop()? {
            Ok(()) => Some(Event::End(TagEnd::Image)),
            Err(error) => error.map(|error| Event::Text(error.into())),
        },
        // MathML is laid out natively by every engine Tyde ships on (WKWebView
        // on desktop and mobile, Chromium under test), so a formula costs no
        // client-side pass and no math font — unlike a JS typesetter.
        Event::InlineMath(latex) => Some(Event::InlineHtml(CowStr::Boxed(
            render_math(&plain_tokens(latex, tokens), DisplayMode::Inline).into_boxed_str(),
        ))),
        Event::DisplayMath(latex) => Some(Event::InlineHtml(CowStr::Boxed(
            render_math(&plain_tokens(latex, tokens), DisplayMode::Block).into_boxed_str(),
        ))),
        Event::Code(code) => Some(Event::Code(plain_tokens(code, tokens))),
        Event::FootnoteReference(label) => {
            Some(Event::FootnoteReference(plain_tokens(label, tokens)))
        }
        Event::Start(Tag::FootnoteDefinition(label)) => Some(Event::Start(
            Tag::FootnoteDefinition(plain_tokens(label, tokens)),
        )),
        Event::Html(s) => Some(Event::Text(s)),
        Event::InlineHtml(s) => Some(Event::Text(s)),
        other => Some(other),
    };
    let events =
        parser.filter_map(|(event, range)| sanitize(event, &range).map(|safe| (safe, range)));
    let mut out = String::with_capacity(source.len() * 2);
    let linked = match review {
        Some(map) => {
            let annotated = pulldown_cmark::TextMergeWithOffset::new(events)
                .flat_map(|(event, range)| map.annotate(event, range));
            link_events(annotated, tokens)
        }
        None => link_events(events.map(|(event, _)| event), tokens),
    };
    html::push_html(&mut out, linked.into_iter());
    out
}

fn link_events<'a>(
    events: impl Iterator<Item = Event<'a>>,
    tokens: &[InlineToken],
) -> Vec<Event<'a>> {
    // Autolink bare URLs. Code-block text was consumed above and inline code
    // is a separate `Event::Code`, so only genuine prose `Text` events reach
    // this stage; `wrap_depth` additionally skips text nested in a surviving
    // link (nested <a> is invalid) or image (it becomes the alt attribute).
    //
    // pulldown-cmark splits `Text` at emphasis-delimiter candidates (`_`,
    // `*`, `~`) even when they end up staying literal, so consecutive `Text`
    // events must be merged before scanning — otherwise a URL such as
    // `…/wiki/Foo_(bar)` arrives in pieces and only `…/Foo` gets linked.
    let mut linked: Vec<Event> = Vec::new();
    let mut text_buf = String::new();
    let mut wrap_depth = 0usize;
    // Typed tokens are spliced in here, after raw HTML was downgraded to text
    // and before autolinking, so a URL can never run into a token.
    fn flush<'a>(buf: &mut String, out: &mut Vec<Event<'a>>, tokens: &[InlineToken]) {
        if buf.is_empty() {
            return;
        }
        let merged = std::mem::take(buf);
        if tokens.is_empty() {
            out.extend(linkify_text(CowStr::Boxed(merged.into_boxed_str())));
            return;
        }
        for piece in split_tokens(&merged, tokens.len()) {
            match piece {
                TokenPiece::Text(chunk) => {
                    out.extend(linkify_text(CowStr::Boxed(chunk.into_boxed_str())))
                }
                TokenPiece::Token(index) => out.push(Event::InlineHtml(CowStr::Boxed(
                    tokens[index].html.clone().into_boxed_str(),
                ))),
            }
        }
    }
    for ev in events {
        match ev {
            Event::Text(t) if wrap_depth == 0 => {
                text_buf.push_str(&t);
                continue;
            }
            // Link text and image alt text: a nested <a> or markup in an alt
            // attribute is invalid, so tokens collapse to their plain text.
            Event::Text(t) => {
                linked.push(Event::Text(plain_tokens(t, tokens)));
                continue;
            }
            Event::Start(Tag::Link { .. }) | Event::Start(Tag::Image { .. }) => {
                flush(&mut text_buf, &mut linked, tokens);
                wrap_depth += 1;
            }
            Event::End(TagEnd::Link) | Event::End(TagEnd::Image) => {
                wrap_depth = wrap_depth.saturating_sub(1);
            }
            _ => flush(&mut text_buf, &mut linked, tokens),
        }
        linked.push(ev);
    }
    flush(&mut text_buf, &mut linked, tokens);

    linked
}

pub(crate) struct MarkdownBlock {
    pub start: u32,
    pub end: u32,
    pub html: String,
}

// Inserted only *after* all input HTML has been escaped. Keeping one HTML
// stream preserves document-wide references and footnote numbering.
const BLOCK_BREAK: &str = "<!--tyde-md-block-->";

#[derive(Clone, Copy)]
pub(crate) enum MarkdownOrigin<'a> {
    File,
    Diff {
        side: protocol::ReviewDiffSide,
        edits: &'a [bool],
    },
}

impl MarkdownOrigin<'_> {
    fn attributes(self, start: u32, end: u32) -> String {
        let edited = match self {
            Self::Diff { edits, .. }
                if !edits.is_empty() && edits[start as usize - 1..end as usize].contains(&true) =>
            {
                " data-md-edit"
            }
            _ => "",
        };
        format!(r#"data-md-start="{start}" data-md-end="{end}"{edited}"#)
    }
}

struct SourceMap<'a> {
    origin: MarkdownOrigin<'a>,
    lines: FileLines,
    blocks: Vec<(u32, u32)>,
    depth: usize,
    images: usize,
}

impl SourceMap<'_> {
    fn annotate<'a>(
        &mut self,
        event: Event<'a>,
        range: Range<usize>,
    ) -> impl Iterator<Item = Event<'a>> + use<'a> {
        let start = self.lines.line_for_byte(range.start as u32) as u32 + 1;
        let end = self.lines.line_for_byte(range.end.saturating_sub(1) as u32) as u32 + 1;
        let end = end.max(start);
        let mut before = None;
        let mut after = None;
        let mut boundary = None;
        if self.depth == 0 {
            if !self.blocks.is_empty() {
                boundary = Some(Event::Html(BLOCK_BREAK.into()));
            }
            self.blocks.push((start, end));
        }
        let open = || {
            let attrs = self.origin.attributes(start, end);
            Event::InlineHtml(format!("<span {attrs}>").into())
        };
        let close = || Event::InlineHtml("</span>".into());
        match &event {
            Event::Start(tag) => {
                self.depth += 1;
                if matches!(tag, Tag::Image { .. }) {
                    if self.images == 0 {
                        before = Some(open());
                    }
                    self.images += 1;
                }
            }
            Event::End(tag) => {
                self.depth -= 1;
                if matches!(tag, TagEnd::Image) {
                    self.images -= 1;
                    if self.images == 0 {
                        after = Some(close());
                    }
                }
            }
            Event::Text(_)
            | Event::Code(_)
            | Event::InlineHtml(_)
            | Event::FootnoteReference(_)
            | Event::TaskListMarker(_)
                if self.images == 0 =>
            {
                before = Some(open());
                after = Some(close());
            }
            _ => {}
        }
        [boundary, before, Some(event), after].into_iter().flatten()
    }
}

pub(crate) fn review_blocks(input: &str, origin: MarkdownOrigin<'_>) -> Vec<MarkdownBlock> {
    let (source, options) = markdown_source(input);
    // Math normalization changes byte offsets but never inserts or removes lines.
    let mut map = SourceMap {
        origin,
        lines: FileLines::new(&source),
        blocks: Vec::new(),
        depth: 0,
        images: 0,
    };
    let images = match origin {
        MarkdownOrigin::File => MarkdownImages::Render(None),
        MarkdownOrigin::Diff { .. } => MarkdownImages::Reference,
    };
    let html = render_html(&source, options, &[], images, Some(&mut map));
    let raw: Vec<_> = input.lines().collect();
    let mut blocks = Vec::new();
    let mut next = 1;
    let gap = |blocks: &mut Vec<MarkdownBlock>, range: Range<u32>| {
        for n in range {
            let i = n as usize - 1;
            // Reference definitions produce no parser events. An edited
            // destination must remain visible, literal and selectable.
            let changed = matches!(origin, MarkdownOrigin::Diff { edits, .. } if edits.is_empty() || edits[i]);
            let html = if changed && !raw[i].trim().is_empty() {
                let attrs = origin.attributes(n, n);
                format!("<code {attrs}>{}</code>", escape_html(raw[i]))
            } else if let Some(last) = blocks.last_mut()
                && last.html.is_empty()
            {
                last.end = n;
                continue;
            } else {
                String::new()
            };
            blocks.push(MarkdownBlock {
                start: n,
                end: n,
                html,
            });
        }
    };
    for ((start, end), html) in map.blocks.into_iter().zip(html.split(BLOCK_BREAK)) {
        gap(&mut blocks, next..start);
        blocks.push(MarkdownBlock {
            start,
            end,
            html: html.to_owned(),
        });
        next = end + 1;
    }
    gap(&mut blocks, next..raw.len() as u32 + 1);
    blocks
}

/// Rewrite LaTeX's `\(…\)` and `\[…\]` delimiters into the `$…$` / `$$…$$`
/// forms pulldown-cmark's math extension recognizes, and neutralize every
/// other `$` so it can never open a math span.
///
/// **Why a source rewrite and not an event filter.** CommonMark treats `\(` as
/// a backslash escape of ASCII punctuation, so the parser eats the delimiter
/// and hands back a bare `(` that is indistinguishable from one the author
/// typed. A model writing `\(h_y\)` reached the reader as `(h_y)`. By the time
/// events exist the information is gone, so the rewrite has to precede the
/// parse.
///
/// **Why a lone `$` is disarmed rather than honored.** This is a coding tool:
/// `$HOME … $PATH` and `it costs $5 … $10` are ordinary prose here, and inline
/// `$…$` math would silently swallow the span between them, names and all.
/// `\(…\)` covers inline math, and a doubled `$$` is rare enough by accident to
/// keep. Rewriting the lone `$` to `\$` renders the same literal character.
///
/// Code is exempt. The regions to skip come from a real parse rather than
/// hand-rolled fence tracking, so indented blocks, tilde fences, and nested
/// backtick runs are all classified by the same parser that reads the result.
fn rewrite_math_delimiters(input: &str, options: Options) -> String {
    if !input.contains('\\') && !input.contains('$') {
        return input.to_owned();
    }

    let mut out = String::with_capacity(input.len() + 16);
    let mut cursor = 0;
    for code in code_spans(input, options) {
        if code.start > cursor {
            rewrite_prose(&input[cursor..code.start], &mut out);
        }
        if code.end > cursor {
            out.push_str(&input[cursor.max(code.start)..code.end]);
            cursor = code.end;
        }
    }
    if cursor < input.len() {
        rewrite_prose(&input[cursor..], &mut out);
    }
    out
}

/// Byte ranges of the input that are code — inline spans and whole code blocks,
/// fence lines included. A code block's `Start` range already covers its body,
/// and code cannot nest, so the ranges come out disjoint and in document order.
fn code_spans(input: &str, options: Options) -> Vec<Range<usize>> {
    Parser::new_ext(input, options)
        .into_offset_iter()
        .filter_map(|(ev, range)| match ev {
            Event::Start(Tag::CodeBlock(_)) | Event::Code(_) => Some(range),
            _ => None,
        })
        .collect()
}

/// Normalize math delimiters in a run of the input already known to be prose.
fn rewrite_prose(chunk: &str, out: &mut String) {
    let mut chars = chunk.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('(' | ')') => out.push('$'),
                Some('[' | ']') => out.push_str("$$"),
                // A backslash escape consumes whatever follows it, so `\\(`
                // stays a literal backslash plus `(` instead of the second
                // backslash pairing with the paren to open math.
                Some(escaped) => {
                    out.push('\\');
                    out.push(escaped);
                }
                None => out.push('\\'),
            },
            '$' if chars.peek() == Some(&'$') => {
                out.push_str("$$");
                chars.next();
            }
            '$' => out.push_str("\\$"),
            c => out.push(c),
        }
    }
}

/// Render one LaTeX formula to MathML.
///
/// Invalid LaTeX is not an error path: pulldown-latex emits an inline
/// `<merror>` node carrying the offending source, so a typo shows up on screen
/// instead of blanking the formula.
fn render_math(latex: &str, display_mode: DisplayMode) -> String {
    let storage = Storage::new();
    let config = RenderConfig {
        display_mode,
        ..RenderConfig::default()
    };

    let mut mathml = String::new();
    match push_mathml(&mut mathml, LatexParser::new(latex, &storage), config) {
        Ok(()) => mathml,
        // Only reachable if writing into a String fails, which it cannot. A
        // partial write would be unbalanced markup, so show the source rather
        // than emit it — the formula stays readable either way.
        Err(_) => format!("<code>{}</code>", escape_html(latex)),
    }
}

/// Whether a link/image destination is safe to emit into `inner_html`. Allows
/// relative/anchor targets (no scheme) and the `http`, `https`, `mailto`
/// schemes; rejects everything else (`javascript:`, `data:`, `vbscript:`,
/// `file:`, …). Mirrors browser scheme parsing leniency: leading/embedded ASCII
/// whitespace and control characters are ignored when reading the scheme, and a
/// `/`, `?`, or `#` before any `:` means there is no scheme (relative).
fn is_safe_url(url: &str) -> bool {
    let mut scheme = String::new();
    for c in url.chars() {
        match c {
            ':' => return matches!(scheme.as_str(), "http" | "https" | "mailto"),
            '/' | '?' | '#' => return true, // path/query/anchor before any scheme
            c if c.is_ascii_whitespace() || c.is_control() => continue,
            c => scheme.push(c.to_ascii_lowercase()),
        }
    }
    // No ':' at all → relative reference.
    true
}

/// Split a prose text event into text/link/text… events, wrapping each bare
/// `http://`/`https://` URL in a real link so it renders clickable. Only these
/// two schemes are recognized, so every produced destination is safe by
/// construction under [`is_safe_url`].
fn linkify_text(text: CowStr<'_>) -> Vec<Event<'_>> {
    if !text.contains("http") {
        return vec![Event::Text(text)];
    }

    let s: &str = &text;
    let mut events: Vec<Event> = Vec::new();
    let mut cursor = 0; // start of not-yet-emitted plain text
    let mut search = 0;
    while let Some(rel) = s[search..].find("http") {
        let start = search + rel;
        let rest = &s[start..];
        let scheme_len = if rest.starts_with("https://") {
            8
        } else if rest.starts_with("http://") {
            7
        } else {
            search = start + 4;
            continue;
        };
        // Must begin a word: an alphanumeric right before means this is the
        // tail of some other token, not a URL.
        let mid_word = s[..start]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric());
        if mid_word {
            search = start + scheme_len;
            continue;
        }
        // The URL runs to the first whitespace/control char (or angle
        // bracket, which cannot appear raw in a URL), then sheds trailing
        // punctuation that is almost certainly sentence text.
        let end_rel = rest
            .find(|c: char| c.is_whitespace() || c.is_control() || c == '<' || c == '>')
            .unwrap_or(rest.len());
        let url = trim_url_tail(&rest[..end_rel]);
        if url.len() <= scheme_len {
            // Just a scheme with nothing after it — leave as text.
            search = start + scheme_len;
            continue;
        }
        if cursor < start {
            events.push(owned_text(&s[cursor..start]));
        }
        events.push(Event::Start(Tag::Link {
            link_type: LinkType::Autolink,
            dest_url: CowStr::Boxed(url.to_owned().into_boxed_str()),
            title: CowStr::Borrowed(""),
            id: CowStr::Borrowed(""),
        }));
        events.push(owned_text(url));
        events.push(Event::End(TagEnd::Link));
        cursor = start + url.len();
        search = cursor;
    }

    if events.is_empty() {
        return vec![Event::Text(text)];
    }
    if cursor < s.len() {
        events.push(owned_text(&s[cursor..]));
    }
    events
}

fn owned_text(s: &str) -> Event<'static> {
    Event::Text(CowStr::Boxed(s.to_owned().into_boxed_str()))
}

/// Trim trailing sentence punctuation off a candidate bare URL, following the
/// GFM autolink extension: `.,:;!?'"*_~` never end a URL, and a closing
/// bracket is kept only while the URL contains at least as many opening ones
/// (so `…/Foo_(bar)` keeps its `)` but `(see https://x.com/y)` does not).
fn trim_url_tail(mut url: &str) -> &str {
    loop {
        let Some(last) = url.chars().next_back() else {
            return url;
        };
        match last {
            '.' | ',' | ':' | ';' | '!' | '?' | '\'' | '"' | '*' | '_' | '~' => {
                url = &url[..url.len() - last.len_utf8()];
            }
            ')' | ']' | '}' => {
                let open = match last {
                    ')' => '(',
                    ']' => '[',
                    _ => '{',
                };
                if url.matches(last).count() > url.matches(open).count() {
                    url = &url[..url.len() - last.len_utf8()];
                } else {
                    return url;
                }
            }
            _ => return url,
        }
    }
}

fn build_code_block(lang: &str, code: &str, location: Option<(u32, MarkdownOrigin<'_>)>) -> String {
    let code_trimmed = code.strip_suffix('\n').unwrap_or(code);
    // Fenced info strings can carry trailing modifiers (e.g. ```rust ignore`,
    // ```rust no_run`), so the actual language is just the first whitespace-
    // separated token. pulldown-cmark's own HTML renderer splits the same way.
    let lang_token = lang.split_whitespace().next().unwrap_or("");
    let lang_label = if lang_token.is_empty() {
        "text".to_owned()
    } else {
        escape_html(lang_token)
    };
    // Pre-render the code body. If syntect knows the language, emit colored
    // spans directly; otherwise just escape the plain text. Either way the
    // produced HTML is safe to inline — `escape_html` runs over every chunk
    // we don't control.
    let code_html = match syntax_for_lang_token(lang_token) {
        Some(syn) => highlight_to_html(code_trimmed, syn),
        None => escape_html(code_trimmed),
    };

    let code_html = match location {
        Some((first, origin)) if !code.is_empty() => {
            let old = if matches!(
                origin,
                MarkdownOrigin::Diff {
                    side: protocol::ReviewDiffSide::Old,
                    ..
                }
            ) {
                "old "
            } else {
                ""
            };
            code_html.split('\n').enumerate().map(|(i, html)| {
                let line = first + i as u32;
                let attrs = origin.attributes(line, line);
                format!(r#"<span class="md-source-code" {attrs}><button type="button" class="md-code-comment" aria-label="Comment on {old}line {line}"></button>{html}</span>"#)
            }).collect::<Vec<_>>().join("\n")
        }
        _ => code_html,
    };

    // Retain the palette alongside the syntax colors produced for this block.
    let style = code_style();
    let background = color_to_css(style.background);
    let foreground = color_to_css(style.foreground);
    format!(
        "<div class=\"md-code-block\" style=\"--code-background:{background};--code-foreground:{foreground}\">\
         <div class=\"md-code-header\">\
         <span class=\"md-code-lang\" data-language=\"{lang_label}\"></span>\
         <button class=\"md-copy-code\" aria-label=\"Copy\" onclick=\"(() => {{ const c = this.closest('.md-code-block').querySelector('code'); navigator.clipboard.writeText(c.textContent).then(() => {{ this.ariaLabel='\u{2713}'; setTimeout(() => this.ariaLabel='Copy', 1200); }}); }})()\"></button>\
         </div>\
         <pre><code class=\"md-code\">{code_html}</code></pre>\
         </div>"
    )
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::{wasm_bindgen_test, wasm_bindgen_test_configure};
    use web_sys::HtmlElement;

    wasm_bindgen_test_configure!(run_in_browser);

    /// Render `input` into a real element so assertions read what a reader
    /// actually sees. `inner_html` is the production sink for this function, so
    /// parsing through it is what the browser does anyway — and it is the only
    /// way to observe MathML, which the HTML parser builds into real
    /// MathML-namespace nodes rather than plain markup.
    fn rendered(input: &str) -> HtmlElement {
        let document = web_sys::window()
            .expect("window")
            .document()
            .expect("document");
        let host = document.create_element("div").expect("create host");
        host.set_inner_html(&render_markdown(input));
        host.dyn_into::<HtmlElement>().expect("host is an element")
    }

    fn text_of(host: &HtmlElement) -> String {
        host.text_content().unwrap_or_default()
    }

    /// Models write math with LaTeX's `\(…\)` and `\[…\]` delimiters. Those are
    /// backslash escapes of ASCII punctuation under CommonMark, so the parser
    /// ate the delimiters and left the body as prose: the reader saw `(h_y)`,
    /// a literal `\Lambda`, and `[ L_y=(1-h_y)D(\Lambda) ]` instead of a
    /// formula.
    #[wasm_bindgen_test]
    fn latex_delimiters_render_as_math_not_mangled_prose() {
        let host = rendered(
            "Let \\(h_y\\) be the cache-hit rate and \\(\\Lambda\\) the miss rate:\n\n\
             \\[ L_y = (1 - h_y) D(\\Lambda) \\]\n",
        );
        let text = text_of(&host);

        assert!(
            !text.contains('\\'),
            "raw LaTeX leaked into the rendered text: {text:?}"
        );
        assert!(
            text.contains('Λ'),
            "\\Lambda did not become a symbol: {text:?}"
        );
        assert!(
            !text.contains("(h_y)") && !text.contains("[ L_y"),
            "delimiters were stripped to literal brackets: {text:?}"
        );

        let math = host.query_selector_all("math").expect("query math");
        assert_eq!(
            math.length(),
            3,
            "expected two inline formulas and one display formula, got {}: {text:?}",
            math.length()
        );

        // The `\[…\]` form is display math: it renders as its own centered
        // block, not inline with the sentence.
        let display = host
            .query_selector_all("math[display=\"block\"]")
            .expect("query display math");
        assert_eq!(
            display.length(),
            1,
            "`\\[…\\]` did not render as display math"
        );
    }

    /// `$$…$$` is the other delimiter models reach for, and it is unambiguous
    /// enough to support. Single `$` deliberately is not — see
    /// [`prose_dollars_are_never_math`].
    #[wasm_bindgen_test]
    fn double_dollar_renders_as_display_math() {
        let host = rendered("$$ E = mc^2 $$\n");

        let display = host
            .query_selector_all("math[display=\"block\"]")
            .expect("query display math");
        assert_eq!(
            display.length(),
            1,
            "`$$…$$` did not render as display math"
        );
        assert!(
            !text_of(&host).contains('$'),
            "delimiters survived into the text: {:?}",
            text_of(&host)
        );
    }

    /// A single `$` is money or a shell variable far more often than it is
    /// math, and this is a coding tool. Enabling inline `$…$` would turn
    /// `$HOME … $PATH` into a formula and eat both names.
    #[wasm_bindgen_test]
    fn prose_dollars_are_never_math() {
        let host = rendered("Set $HOME before $PATH, and it costs $5 not $10.\n");
        let text = text_of(&host);

        assert_eq!(
            text.trim(),
            "Set $HOME before $PATH, and it costs $5 not $10.",
            "prose dollars were rewritten"
        );
        assert_eq!(
            host.query_selector_all("math")
                .expect("query math")
                .length(),
            0,
            "prose dollars produced a formula"
        );
    }

    /// Math delimiters are prose syntax. Inside a fence or an inline code span
    /// the same bytes are the code the user asked to see, verbatim.
    #[wasm_bindgen_test]
    fn code_keeps_its_backslashes_and_dollars() {
        let host = rendered(
            "Inline `\\(not math\\)` and `$PATH`:\n\n\
             ```sh\n\
             echo \"\\[literal\\]\" $HOME $$\n\
             ```\n",
        );
        let text = text_of(&host);

        assert!(
            text.contains("\\(not math\\)") && text.contains("$PATH"),
            "inline code was rewritten: {text:?}"
        );
        assert!(
            text.contains("echo \"\\[literal\\]\" $HOME $$"),
            "fenced code was rewritten: {text:?}"
        );
        assert_eq!(
            host.query_selector_all("math")
                .expect("query math")
                .length(),
            0,
            "code produced a formula"
        );
    }

    /// Invalid LaTeX must stay visible. Dropping it would lose content the
    /// model meant to communicate, with nothing on screen to say so.
    #[wasm_bindgen_test]
    fn invalid_latex_stays_visible() {
        let host = rendered("Broken: \\(\\frobnicate{x}\\)\n");
        let text = text_of(&host);

        assert!(
            text.contains("frobnicate"),
            "invalid LaTeX rendered as nothing: {text:?}"
        );
    }
}
