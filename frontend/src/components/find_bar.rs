use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use leptos::prelude::*;
use wasm_bindgen::{JsCast, JsValue, prelude::wasm_bindgen};

use crate::line_source::LineSource;
use crate::state::{AppState, TabId, TabScrollState};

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

/// A tab owns the input, even when an update replaces the rows it searches.
#[derive(Clone)]
pub struct FindState {
    pub query: RwSignal<String>,
    pub case_sensitive: RwSignal<bool>,
    pub whole_word: RwSignal<bool>,
    pub use_regex: RwSignal<bool>,
    pub active_index: RwSignal<i32>,
    pub results: Memo<Arc<SearchResults>>,
    source: RwSignal<Option<Signal<LineSource>>>,
    reveal_requested: RwSignal<bool>,
}

impl FindState {
    pub fn new(open: RwSignal<bool>) -> Self {
        let source = RwSignal::new(None::<Signal<LineSource>>);
        let query = RwSignal::new(String::new());
        let case_sensitive = RwSignal::new(false);
        let whole_word = RwSignal::new(false);
        let use_regex = RwSignal::new(false);
        let active_index = RwSignal::new(-1i32);

        let results = Memo::new(move |_| {
            if !open.get() || query.with(|text| text.trim().is_empty()) {
                return Arc::new(SearchResults::default());
            }
            let Some(lines) = source.get() else {
                return Arc::new(SearchResults::default());
            };
            let q = query.get();
            let cs = case_sensitive.get();
            let ww = whole_word.get();
            let rx = use_regex.get();
            Arc::new(match compute_matches(&lines.get(), &q, cs, ww, rx) {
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
            source,
            reveal_requested: RwSignal::new(false),
        }
    }

    pub fn bind(&self, lines: Signal<LineSource>, reveal: impl Fn(usize) -> bool + 'static) {
        let source = self.source;
        source.set(Some(lines));
        on_cleanup(move || {
            if source.try_get_untracked() == Some(Some(lines)) {
                source.set(None);
            }
        });

        // Only user actions request a reveal. Keep a request made during
        // loading until the body has published its virtual scroll extent.
        let request = self.reveal_requested;
        let active = self.active_index;
        let results = self.results;
        Effect::new(move |_| {
            if !request.get() {
                return;
            }
            if let Ok(index) = usize::try_from(active.get_untracked())
                && let Some(&line) = results.get_untracked().match_lines.get(index)
                && !reveal(line)
            {
                return;
            }
            *request.write_untracked() = false;
        });
    }

    pub fn has_source(&self) -> bool {
        self.source.with(Option::is_some)
    }

    fn query_changed(&self) {
        self.active_index.set(0);
        self.reveal_requested.set(true);
    }
}

#[component]
pub fn FindBar(find: FindState, #[prop(optional)] hidden: Signal<bool>) -> impl IntoView {
    let open = expect_context::<AppState>().find_bar_open;
    view! {
        <Show when=move || open.get() && !hidden.get()>
            <FindInput find=find.clone() />
        </Show>
    }
}

#[component]
fn FindInput(find: FindState) -> impl IntoView {
    let state = expect_context::<AppState>();
    let input_ref = NodeRef::<leptos::html::Input>::new();
    let request = find.reveal_requested;
    on_cleanup(move || {
        request.try_set(false);
    });

    // Focus the input whenever the bar opens.
    Effect::new(move |_| {
        if state.find_bar_open.get()
            && let Some(el) = input_ref.get()
        {
            if let Err(error) = el.focus() {
                web_sys::console::error_2(&"Could not focus Find".into(), &error);
            } else {
                el.select();
            }
        }
    });

    // Reset active index when results change.
    let find_for_effect = find.clone();
    Effect::new(move |_| {
        if !find_for_effect.has_source() {
            return;
        }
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

    let on_input = {
        let find = find.clone();
        move |ev: leptos::ev::Event| {
            let val = event_target_value(&ev);
            find.query.set(val);
            find.query_changed();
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
        move |_| {
            find.case_sensitive.update(|v| *v = !*v);
            find.query_changed();
        }
    };
    let toggle_word = {
        let find = find.clone();
        move |_| {
            find.whole_word.update(|v| *v = !*v);
            find.query_changed();
        }
    };
    let toggle_regex = {
        let find = find.clone();
        move |_| {
            find.use_regex.update(|v| *v = !*v);
            find.query_changed();
        }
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
            if !find.has_source() {
                String::new()
            } else if total == 0 {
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
    find.reveal_requested.set(true);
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
    tab_id: Option<TabId>,
) -> bool {
    let height = f64::from(port.client_height());
    if height == 0.0 {
        return false;
    }
    // A refresh can replace this port before the browser dispatches scroll.
    let state = expect_context::<AppState>();
    let publish = move |top: i32| {
        scroll_top.set(f64::from(top));
        if let Some(id) = tab_id {
            state.save_tab_scroll_state(id, TabScrollState { scroll_top: top });
        }
    };
    let target = line_top + (line_height - height) / 2.0;
    port.set_scroll_top(target.round() as i32);
    publish(port.scroll_top());
    leptos::task::spawn_local_scoped_with_cancellation(async move {
        leptos::task::tick().await;
        let selector = format!("[data-find-idx='{match_index}']");
        if let Ok(Some(line)) = port.query_selector(&selector) {
            let rect = line.get_bounding_client_rect();
            let viewport = port.get_bounding_client_rect();
            let shift = (rect.top() + rect.bottom() - viewport.top() - viewport.bottom()) / 2.0;
            if shift.abs() >= 0.5 {
                port.set_scroll_top(port.scroll_top() + shift.round() as i32);
                publish(port.scroll_top());
            }
        }
    });
    true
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
