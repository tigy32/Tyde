use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use leptos::prelude::*;
use wasm_bindgen::{JsCast, JsValue, prelude::wasm_bindgen};

use crate::line_source::{FileLines, LineSource};
use crate::state::AppState;

// ── Search data ────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SearchResults {
    pub error: Option<String>,
    /// Ordered list of line indices that contain matches.
    pub match_lines: Vec<usize>,
    /// Quick membership test.
    pub match_set: HashSet<usize>,
    /// Character byte-ranges of each match within a given line.
    pub ranges_by_line: HashMap<usize, Vec<(usize, usize)>>,
}

/// Shared search state provided via Leptos context. Created by the parent
/// view (DiffView / FileView) and consumed by both the `FindBar` component
/// and the line-rendering code that applies highlight classes.
#[derive(Clone)]
pub struct FindState {
    pub query: RwSignal<String>,
    pub case_sensitive: RwSignal<bool>,
    pub whole_word: RwSignal<bool>,
    pub use_regex: RwSignal<bool>,
    pub active_index: RwSignal<i32>,
    pub results: Memo<Arc<SearchResults>>,
}

impl FindState {
    /// Build a new `FindState` whose `results` memo searches over the
    /// supplied line source whenever the query or toggle signals change.
    ///
    /// Pass any `LineSource` flavor: `LineSource::File(FileLines)` for
    /// the file viewer (zero per-line allocation; lines are sliced from
    /// an `Arc<str>` of the whole file), or `LineSource::Owned` for the
    /// diff viewer (which builds its searchable line list eagerly).
    pub fn new(lines: LineSource) -> Self {
        Self::from_source_fn(move || lines.clone())
    }

    /// Build a `FindState` over a line source that can change while the view
    /// stays mounted — the diff viewer's, which grows when the user reveals
    /// context around a hunk. `source` is called inside the results memo, so
    /// any signal it reads re-runs the search and keeps every row's flat
    /// search index pointing at the line it actually renders.
    pub fn from_source_fn(source: impl Fn() -> LineSource + Send + Sync + 'static) -> Self {
        let query = RwSignal::new(String::new());
        let case_sensitive = RwSignal::new(false);
        let whole_word = RwSignal::new(false);
        let use_regex = RwSignal::new(false);
        let active_index = RwSignal::new(-1i32);

        let results = Memo::new(move |_| {
            let q = query.get();
            let cs = case_sensitive.get();
            let ww = whole_word.get();
            let rx = use_regex.get();
            Arc::new(match compute_matches(&source(), &q, cs, ww, rx) {
                Ok(matches) => matches,
                Err(error) => SearchResults {
                    error: Some(error),
                    ..Default::default()
                },
            })
        });

        Self {
            query,
            case_sensitive,
            whole_word,
            use_regex,
            active_index,
            results,
        }
    }

    /// Convenience for the file viewer: build from a whole-file string.
    pub fn from_file(content: &str) -> (Self, FileLines) {
        let f = FileLines::new(content);
        (Self::new(LineSource::File(f.clone())), f)
    }
}

// ── FindBar component ──────────────────────────────────────────────────

/// The search toolbar rendered inside a file or diff view. Reads and
/// writes `FindState` from Leptos context.
#[component]
pub fn FindBar(reveal: Callback<usize>) -> impl IntoView {
    let state = expect_context::<AppState>();
    let find = expect_context::<FindState>();

    let input_ref = NodeRef::<leptos::html::Input>::new();

    // Focus the input whenever the bar opens.
    Effect::new(move |_| {
        if state.find_bar_open.get()
            && let Some(el) = input_ref.get()
        {
            let _ = el.focus();
            el.select();
        }
    });

    // Reset active index when results change.
    let find_for_effect = find.clone();
    Effect::new(move |_| {
        let r = find_for_effect.results.get();
        if r.match_lines.is_empty() {
            find_for_effect.active_index.set(-1);
        } else {
            let idx = find_for_effect.active_index.get_untracked();
            if idx < 0 || idx >= r.match_lines.len() as i32 {
                find_for_effect.active_index.set(0);
            }
        }
    });

    // Scroll to the active match whenever it changes.
    let find_for_scroll = find.clone();
    Effect::new(move |_| {
        let idx = find_for_scroll.active_index.get();
        if idx < 0 {
            return;
        }
        let results = find_for_scroll.results.get();
        let Some(&line_idx) = results.match_lines.get(idx as usize) else {
            return;
        };
        reveal.run(line_idx);
    });

    let on_input = {
        let find = find.clone();
        move |ev: leptos::ev::Event| {
            let val = event_target_value(&ev);
            find.query.set(val);
        }
    };

    let on_keydown = {
        let find = find.clone();
        let state = state.clone();
        move |ev: leptos::ev::KeyboardEvent| match ev.key().as_str() {
            "Enter" => {
                ev.prevent_default();
                navigate(&find, if ev.shift_key() { -1 } else { 1 });
            }
            "Escape" => {
                ev.prevent_default();
                ev.stop_propagation();
                close_find(&state, &find);
            }
            _ => {}
        }
    };

    let toggle_case = {
        let find = find.clone();
        move |_| find.case_sensitive.update(|v| *v = !*v)
    };
    let toggle_word = {
        let find = find.clone();
        move |_| find.whole_word.update(|v| *v = !*v)
    };
    let toggle_regex = {
        let find = find.clone();
        move |_| find.use_regex.update(|v| *v = !*v)
    };

    let on_prev = {
        let find = find.clone();
        move |_| navigate(&find, -1)
    };
    let on_next = {
        let find = find.clone();
        move |_| navigate(&find, 1)
    };

    let on_close = {
        let find = find.clone();
        let state = state.clone();
        move |_| close_find(&state, &find)
    };

    let case_class = {
        let find = find.clone();
        move || {
            if find.case_sensitive.get() {
                "find-toggle-btn active"
            } else {
                "find-toggle-btn"
            }
        }
    };
    let word_class = {
        let find = find.clone();
        move || {
            if find.whole_word.get() {
                "find-toggle-btn active"
            } else {
                "find-toggle-btn"
            }
        }
    };
    let regex_class = {
        let find = find.clone();
        move || {
            if find.use_regex.get() {
                "find-toggle-btn active"
            } else {
                "find-toggle-btn"
            }
        }
    };

    let count_text = {
        let find = find.clone();
        move || {
            if find.results.get().error.is_some() {
                return "ERR".to_string();
            }
            let results = find.results.get();
            let total = results.match_lines.len();
            let idx = find.active_index.get();
            if total == 0 {
                let q = find.query.get();
                if q.trim().is_empty() {
                    String::new()
                } else {
                    "0/0".to_string()
                }
            } else if idx >= 0 {
                format!("{}/{}", idx + 1, total)
            } else {
                format!("0/{total}")
            }
        }
    };

    let count_class = {
        let find = find.clone();
        move || {
            if find.results.get().error.is_some() {
                "find-count find-count-error"
            } else {
                "find-count"
            }
        }
    };

    let nav_disabled = {
        let find = find.clone();
        move || find.results.get().match_lines.is_empty()
    };

    view! {
        <div class="find-bar">
            <input
                type="text"
                class="find-input"
                placeholder="Find"
                node_ref=input_ref
                prop:value=move || find.query.get()
                on:input=on_input
                on:keydown=on_keydown
                aria-label="Find"
                aria-invalid=move || find.results.get().error.is_some().to_string()
            />
            <button
                type="button"
                class=case_class
                title="Match case"
                aria-label="Match case"
                on:click=toggle_case
            >
                "Aa"
            </button>
            <button
                type="button"
                class=word_class
                title="Whole word"
                aria-label="Whole word"
                on:click=toggle_word
            >
                "W"
            </button>
            <button
                type="button"
                class=regex_class
                title="Regex"
                aria-label="Regex"
                on:click=toggle_regex
            >
                ".*"
            </button>
            <span class=count_class title=move || find.results.get().error.clone()>{count_text}</span>
            <button
                type="button"
                class="find-nav-btn"
                title="Previous match"
                aria-label="Previous match"
                disabled=nav_disabled
                on:click=on_prev
            >
                "\u{2191}"
            </button>
            <button
                type="button"
                class="find-nav-btn"
                title="Next match"
                aria-label="Next match"
                disabled=nav_disabled
                on:click=on_next
            >
                "\u{2193}"
            </button>
            <button
                type="button"
                class="find-close-btn"
                title="Close find"
                aria-label="Close find"
                on:click=on_close
            >
                "\u{00d7}"
            </button>
        </div>
    }
}

// ── Inline highlight helper ────────────────────────────────────────────

/// Render a line's text with matching character ranges wrapped in
/// `<span class="find-inline-match">`. Used by diff line rendering; file
/// view relies on line-level highlighting only (because highlight.js owns
/// the inline DOM).
// `use<>` precise-capture: the body fully owns its output (`.into_any()` over
// `to_owned()` slices), so the returned view borrows nothing from `text` /
// `ranges`. The annotation lets callers (e.g. the search panel) embed the view
// in a `'static` context instead of being pinned to the argument lifetimes.
pub fn render_text_with_highlights(text: &str, ranges: &[(usize, usize)]) -> impl IntoView + use<> {
    if ranges.is_empty() {
        return view! { <span class="diff-text">{text.to_owned()}</span> }.into_any();
    }

    let mut fragments: Vec<AnyView> = Vec::new();
    let mut pos = 0usize;
    for &(start, end) in ranges {
        let start = start.min(text.len());
        let end = end.min(text.len());
        if start > pos {
            let slice = text[pos..start].to_owned();
            fragments.push(view! { <>{slice}</> }.into_any());
        }
        if end > start {
            let slice = text[start..end].to_owned();
            fragments.push(view! { <span class="find-inline-match">{slice}</span> }.into_any());
        }
        pos = end;
    }
    if pos < text.len() {
        let slice = text[pos..].to_owned();
        fragments.push(view! { <>{slice}</> }.into_any());
    }
    view! { <span class="diff-text">{fragments}</span> }.into_any()
}

// ── Private helpers ────────────────────────────────────────────────────

fn navigate(find: &FindState, direction: i32) {
    let results = find.results.get();
    let total = results.match_lines.len() as i32;
    if total == 0 {
        return;
    }
    let idx = find.active_index.get_untracked();
    let next = if idx < 0 || idx >= total {
        if direction > 0 { 0 } else { total - 1 }
    } else {
        (idx + direction + total) % total
    };
    find.active_index.set(next);
}

fn close_find(state: &AppState, find: &FindState) {
    state.find_bar_open.set(false);
    find.query.set(String::new());
    find.active_index.set(-1);
}

/// Move the owning virtual window first. Once it has published the target
/// row, include actual header and inline review heights in the alignment.
pub fn reveal_match(
    port: web_sys::Element,
    scroll_top: RwSignal<f64>,
    line_height: f64,
    line_top: f64,
    match_index: usize,
) {
    let height = f64::from(port.client_height());
    if height == 0.0 {
        return;
    }
    let target = line_top + (line_height - height) / 2.0;
    port.set_scroll_top(target.round() as i32);
    scroll_top.set(f64::from(port.scroll_top()));
    leptos::task::spawn_local_scoped_with_cancellation(async move {
        leptos::task::tick().await;
        let selector = format!("[data-find-idx='{match_index}']");
        if let Ok(Some(line)) = port.query_selector(&selector) {
            let rect = line.get_bounding_client_rect();
            let viewport = port.get_bounding_client_rect();
            let shift = (rect.top() + rect.bottom() - viewport.top() - viewport.bottom()) / 2.0;
            if shift.abs() >= 0.5 {
                port.set_scroll_top(port.scroll_top() + shift.round() as i32);
                scroll_top.set(f64::from(port.scroll_top()));
            }
        }
    });
}

fn compute_matches(
    lines: &LineSource,
    query: &str,
    case_sensitive: bool,
    whole_word: bool,
    use_regex: bool,
) -> Result<SearchResults, String> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(SearchResults::default());
    }
    let regex = build_js_regex(query, case_sensitive, whole_word, use_regex)?;
    let mut result = SearchResults::default();
    let n = lines.len();
    for i in 0..n {
        let line = lines.line(i);
        let ranges = find_ranges_in_line(line, &regex)?;
        if !ranges.is_empty() {
            result.match_lines.push(i);
            result.match_set.insert(i);
            result.ranges_by_line.insert(i, ranges);
        }
    }
    Ok(result)
}

#[wasm_bindgen]
extern "C" {
    // js_sys::RegExp::new is not a catching binding. Incomplete patterns
    // are ordinary input while the user types.
    #[wasm_bindgen(catch, js_name = RegExp)]
    fn compile_regex(pattern: &str, flags: &str) -> Result<js_sys::RegExp, JsValue>;
}

fn build_js_regex(
    query: &str,
    case_sensitive: bool,
    whole_word: bool,
    use_regex: bool,
) -> Result<js_sys::RegExp, String> {
    let pattern = if use_regex {
        query.to_owned()
    } else {
        escape_regex(query)
    };

    let pattern = if whole_word {
        format!(r"\b(?:{pattern})\b")
    } else {
        pattern
    };

    let flags = if case_sensitive { "gu" } else { "giu" };
    compile_regex(&pattern, flags)
        .map_err(|error| error.unchecked_into::<js_sys::Error>().message().into())
}

fn escape_regex(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '.' | '*' | '+' | '?' | '^' | '$' | '{' | '}' | '(' | ')' | '|' | '[' | ']' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn find_ranges_in_line(line: &str, regex: &js_sys::RegExp) -> Result<Vec<(usize, usize)>, String> {
    let mut ranges = Vec::new();
    // matchAll advances past empty matches by Unicode code point. Walk the
    // source once alongside its ordered UTF-16 offsets to recover byte ranges.
    let mut chars = line.chars();
    let mut units = 0;
    let mut byte = 0;
    let mut byte_offset = |target: u32| {
        while units < target {
            let ch = chars.next().ok_or("Match outside line")?;
            units += ch.len_utf16() as u32;
            byte += ch.len_utf8();
        }
        Ok::<usize, String>(byte)
    };
    for hit in js_sys::JsString::from(line).match_all(regex) {
        let hit = hit
            .map_err(|error| String::from(error.unchecked_into::<js_sys::Error>().message()))?
            .unchecked_into::<js_sys::RegExpMatchArray>();
        let length = hit.get(0).ok_or("Missing match text")?.length();
        if length > 0 {
            let start = hit.index();
            ranges.push((byte_offset(start)?, byte_offset(start + length)?));
        }
    }
    Ok(ranges)
}
