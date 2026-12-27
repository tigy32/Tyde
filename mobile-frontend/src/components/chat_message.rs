use leptos::prelude::*;

use crate::components::tool_card::{ToolCardDisclosures, ToolCardView};
use crate::state::{AgentRef, AppState, ChatRowId, StreamingState, ToolRequestEntry};

pub(crate) fn render_message_images(images: Vec<protocol::ImageData>) -> impl IntoView {
    view! { <super::image_viewer::ImageGallery images=images /> }
}

fn compact_token_count(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}m", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

fn full_token_count(tokens: u64) -> String {
    let digits = tokens.to_string();
    let mut formatted = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            formatted.push(',');
        }
        formatted.push(character);
    }
    formatted
}

fn compaction_outcome_text(event: &protocol::ContextCompactionTimelineEvent) -> &'static str {
    use protocol::{CompactionMutation, ContextCompactionTimelineStatus};

    match (event.status, event.mutation) {
        (
            ContextCompactionTimelineStatus::Completed,
            CompactionMutation::NotObserved
            | CompactionMutation::Completed
            | CompactionMutation::MayHaveMutated,
        ) => "Context compacted",
        (ContextCompactionTimelineStatus::Failed, CompactionMutation::NotObserved) => {
            "Compaction failed. Context is unchanged."
        }
        (ContextCompactionTimelineStatus::Failed, CompactionMutation::Completed) => {
            "Context compacted, but finalization failed."
        }
        (ContextCompactionTimelineStatus::Failed, CompactionMutation::MayHaveMutated) => {
            "Compaction failed. Context may have changed."
        }
    }
}

#[component]
pub fn ContextCompactionMarkerView(
    event: protocol::ContextCompactionTimelineEvent,
) -> impl IntoView {
    let outcome = compaction_outcome_text(&event);
    let suppress_metrics = event.status == protocol::ContextCompactionTimelineStatus::Failed
        && event.mutation == protocol::CompactionMutation::NotObserved;
    let metrics = if suppress_metrics {
        None
    } else {
        match (event.metrics.before_tokens, event.metrics.after_tokens) {
            (Some(before), Some(after)) => Some(format!(
                "{} → {} tokens",
                compact_token_count(before),
                compact_token_count(after)
            )),
            (Some(before), None) => Some(format!("from {} tokens", compact_token_count(before))),
            (None, Some(after)) => Some(format!("to {} tokens", compact_token_count(after))),
            (None, None) => None,
        }
    };
    let visible = metrics
        .as_ref()
        .map(|compact| format!("{outcome} · {compact}"))
        .unwrap_or_else(|| outcome.to_owned());
    let accessible = if suppress_metrics {
        outcome.to_owned()
    } else {
        match (
            event.status,
            event.metrics.before_tokens,
            event.metrics.after_tokens,
        ) {
            (protocol::ContextCompactionTimelineStatus::Completed, Some(before), Some(after)) => {
                format!(
                    "Context compacted from {} tokens to {} tokens.",
                    full_token_count(before),
                    full_token_count(after)
                )
            }
            (protocol::ContextCompactionTimelineStatus::Completed, Some(before), None) => {
                format!(
                    "Context compacted from {} tokens. Final token count is unavailable.",
                    full_token_count(before)
                )
            }
            (protocol::ContextCompactionTimelineStatus::Completed, None, Some(after)) => {
                format!(
                    "Context compacted to {} tokens. Prior token count is unavailable.",
                    full_token_count(after)
                )
            }
            (protocol::ContextCompactionTimelineStatus::Failed, Some(before), Some(after)) => {
                format!(
                    "{outcome} Token count changed from {} tokens to {} tokens.",
                    full_token_count(before),
                    full_token_count(after)
                )
            }
            (protocol::ContextCompactionTimelineStatus::Failed, Some(before), None) => {
                format!(
                    "{outcome} Context was {} tokens before the attempt.",
                    full_token_count(before)
                )
            }
            (protocol::ContextCompactionTimelineStatus::Failed, None, Some(after)) => {
                format!(
                    "{outcome} Context is {} tokens after the attempt.",
                    full_token_count(after)
                )
            }
            (
                protocol::ContextCompactionTimelineStatus::Completed
                | protocol::ContextCompactionTimelineStatus::Failed,
                None,
                None,
            ) => outcome.to_owned(),
        }
    };

    view! {
        <div
            class="chat-compaction-marker"
            data-mobile-test="chat-compaction-marker"
            data-marker-id=event.marker_id.0
        >
            <span aria-hidden="true">{visible}</span>
            <span class="visually-hidden">{accessible}</span>
        </div>
    }
}

/// The per-request token usage shown by default on a mobile chat row, or `None`
/// when the backend didn't report it (no fake-zero figure). Mirrors the desktop
/// footer default.
fn request_scope(usage: &protocol::MessageTokenUsage) -> Option<protocol::TokenUsage> {
    usage.request.known_usage().cloned()
}

/// `in:N (cached N) out:N (reasoning N)`, the same breakdown desktop's token
/// badge shows. A part that is zero or unreported is omitted.
fn token_figures(usage: &protocol::TokenUsage) -> String {
    let part = |label: &str, tokens: Option<u64>| match tokens {
        Some(tokens) if tokens > 0 => format!(" ({label} {tokens})"),
        _ => String::new(),
    };
    format!(
        "in:{}{} out:{}{}",
        usage.prompt_tokens(),
        part("cached", usage.cached_prompt_tokens),
        usage.output_tokens,
        part("reasoning", usage.reasoning_tokens),
    )
}

/// The turn + cumulative scopes, shown only inside the expandable details so
/// the wider cumulative figure never dominates the row by default. Only scopes
/// the backend actually reported are returned; unavailable/absent scopes are
/// omitted (never a fake zero).
fn detail_scopes(usage: &protocol::MessageTokenUsage) -> Vec<(&'static str, protocol::TokenUsage)> {
    [("Turn", &usage.turn), ("Cumulative", &usage.cumulative)]
        .into_iter()
        .filter_map(|(label, scope)| scope.known_usage().map(|u| (label, u.clone())))
        .collect()
}

/// `(css class, test id, display name)` for a message's author.
fn sender_identity(sender: &protocol::MessageSender) -> (&'static str, &'static str, String) {
    match sender {
        protocol::MessageSender::User => ("user", "chat-message-user", "You".to_string()),
        protocol::MessageSender::Assistant { agent } => {
            ("assistant", "chat-message-assistant", agent.clone())
        }
        protocol::MessageSender::Agent { agent } => {
            ("agent", "chat-message-agent", format!("{agent} · Agent"))
        }
        protocol::MessageSender::System => ("system", "chat-message-system", "System".to_string()),
        protocol::MessageSender::Warning => {
            ("system", "chat-message-warning", "Warning".to_string())
        }
        protocol::MessageSender::Error => ("error", "chat-message-error", "Error".to_string()),
    }
}

fn streaming_body(streaming: StreamingState, stream_paint: Trigger) -> impl IntoView {
    let StreamingState {
        agent_name,
        model,
        text,
        reasoning,
        ..
    } = streaming;
    let has_reasoning = {
        let reasoning = reasoning.clone();
        move || reasoning.with(|text| !text.is_empty())
    };
    view! {
        <div class="message-header">
            <span class="sender-name">{agent_name}</span>
            {model.filter(|model| !model.is_empty()).map(|model| view! {
                <span class="model-badge">{model}</span>
            })}
        </div>
        <Show when=has_reasoning>
            <div class="reasoning-block">
                <div class="reasoning-label">"Thinking..."</div>
                <div class="reasoning-text">{
                    let reasoning = reasoning.clone();
                    move || reasoning.get()
                }</div>
            </div>
        </Show>
        <super::chat_view::StreamingMarkdown text=text paint=stream_paint />
    }
}

/// Everything above the tool cards in a completed row. Only the model can
/// change after the message is complete, so it alone is read reactively.
fn completed_body(
    message: protocol::ChatMessage,
    sender_name: String,
    model: Memo<Option<String>>,
) -> impl IntoView {
    let content = if matches!(message.sender, protocol::MessageSender::Assistant { .. }) {
        crate::markdown::render_chat_markdown(&message.content, &message.inline_images)
    } else {
        crate::markdown::render_markdown(&message.content)
    };
    let images = message.images.unwrap_or_default();
    let reasoning = message
        .reasoning
        .map(|reasoning| reasoning.text)
        .filter(|text| !text.trim().is_empty());
    view! {
        <div class="message-header">
            <span class="sender-name">{sender_name}</span>
            {move || model.get().filter(|model| !model.is_empty()).map(|model| view! {
                <span class="model-badge" data-mobile-test="chat-message-model">{model}</span>
            })}
        </div>

        {reasoning.map(|text| view! {
            <details class="reasoning-block" data-mobile-test="chat-message-reasoning">
                <summary class="reasoning-label">"Reasoning"</summary>
                <div class="reasoning-text">{text}</div>
            </details>
        })}

        <div class="message-content" data-mobile-test="chat-message-content" inner_html=content></div>

        {(!images.is_empty()).then(|| render_message_images(images))}
    }
}

/// One message in the transcript, from its first streamed token onwards.
///
/// The row stays mounted for as long as `row_id` is in the transcript and
/// re-renders only the parts whose data changed, so whatever the reader opened
/// or scrolled inside it survives unrelated events, tool results, late token
/// usage, and the reply completing.
///
/// `data-mobile-test` exposes the sender role for tests
/// (`chat-message-user`, `chat-message-assistant`, etc) so a regression
/// can assert "the second user message says X" without depending on
/// CSS class identity.
///
/// `owner_agent_ref` is the chat-map key this row belongs to — the agent whose
/// stream produced it, on the host that owns that stream. It is passed down
/// explicitly rather than read from `state.active_agent`, because the active
/// agent is mutable navigation state: it changes the instant the user opens
/// another chat, while this row still belongs to the stream it came from.
/// Tool cards need the owning host to resolve child agents (see
/// [`crate::components::tool_card::ToolCardView`]).
#[component]
pub fn ChatMessageView(
    owner_agent_ref: AgentRef,
    row_id: ChatRowId,
    #[prop(optional)] stream_paint: Trigger,
) -> impl IntoView {
    let state = expect_context::<AppState>();
    let owner = StoredValue::new(owner_agent_ref);
    let state = StoredValue::new(state);
    let streaming = move || {
        state.with_value(|state| {
            state.streaming_text.with(|streams| {
                owner.with_value(|owner| {
                    streams
                        .get(owner)
                        .filter(|streaming| streaming.row_id == row_id)
                        .cloned()
                })
            })
        })
    };

    // `None` while the reply is still streaming.
    let sender = Memo::new(move |_| {
        state.with_value(|state| {
            owner.with_value(|owner| {
                state.with_chat_row(owner, row_id, |entry| {
                    sender_identity(&entry.message.sender)
                })
            })
        })
    });
    let model = Memo::new(move |_| {
        state
            .with_value(|state| {
                owner.with_value(|owner| {
                    state.with_chat_row(owner, row_id, |entry| {
                        entry
                            .message
                            .model_info
                            .as_ref()
                            .map(|info| info.model.clone())
                    })
                })
            })
            .flatten()
    });
    let token_usage = Memo::new(move |_| {
        state
            .with_value(|state| {
                owner.with_value(|owner| {
                    state.with_chat_row(owner, row_id, |entry| entry.message.token_usage.clone())
                })
            })
            .flatten()
    });
    let expanded = RwSignal::new(false);

    // The same signal before and after completion.
    let tools = untrack(|| {
        state
            .with_value(|state| {
                owner.with_value(|owner| {
                    state.with_chat_row(owner, row_id, |entry| entry.tool_requests.clone())
                })
            })
            .or_else(|| streaming().map(|streaming| streaming.tool_requests))
    });
    if tools.is_none() {
        log::error!("transcript row {row_id:?} was mounted without a message or a stream");
    }

    let body = move || match sender.get() {
        Some((_, _, sender_name)) => untrack(|| {
            state.with_value(|state| {
                owner.with_value(|owner| {
                    state.with_chat_row(owner, row_id, |entry| entry.message.clone())
                })
            })
        })
        .map(|message| completed_body(message, sender_name, model).into_any()),
        None => {
            untrack(streaming).map(|streaming| streaming_body(streaming, stream_paint).into_any())
        }
    };

    view! {
        <div
            class=move || sender.with(|sender| match sender {
                Some((class, _, _)) => format!("chat-message {class}"),
                None => "chat-message assistant streaming".to_owned(),
            })
            data-mobile-test=move || sender.with(|sender| match sender {
                Some((_, test, _)) => (*test).to_owned(),
                None => "chat-streaming".to_owned(),
            })
            role=move || {
                (crate::native::is_native() && sender.with(Option::is_some))
                    .then(|| "article".to_owned())
            }
            aria-label=move || {
                sender.with(|sender| {
                    let (class, _, name) = sender.as_ref()?;
                    crate::native::is_native().then(|| match *class {
                        "assistant" => "Assistant message".to_owned(),
                        _ => format!("Message from {name}"),
                    })
                })
            }
        >
            {body}

            {tools.map(|tools| view! { <MessageToolCards owner_agent_ref=owner.get_value() tools=tools /> })}

            // Token usage — the request scope shows by default; the wider turn +
            // cumulative scopes sit behind an explicit tap-to-expand so they can
            // never dominate the row. Collapsed details are not rendered at all,
            // so the default row is genuinely request-only.
            {move || token_usage.get().and_then(|usage| {
                let request_usage = request_scope(&usage);
                let detail_scopes = detail_scopes(&usage);
                if request_usage.is_none() && detail_scopes.is_empty() {
                    return None;
                }
                let summary_label = match &request_usage {
                    Some(u) => format!("Request: {}", token_figures(u)),
                    None => "Tokens".to_owned(),
                };
                let has_details = !detail_scopes.is_empty();
                let detail_data = detail_scopes;
                Some(view! {
                    <div class="token-usage" data-mobile-test="chat-message-tokens">
                        {if has_details {
                            let summary_label = summary_label.clone();
                            view! {
                                <button
                                    class="token-summary"
                                    type="button"
                                    data-mobile-test="chat-message-token-toggle"
                                    aria-expanded=move || if expanded.get() { "true" } else { "false" }
                                    on:click=move |_| expanded.update(|e| *e = !*e)
                                >
                                    <span class="token-value" data-mobile-test="chat-message-token-summary">
                                        {summary_label}
                                    </span>
                                    <span
                                        class="token-chevron"
                                        class:open=move || expanded.get()
                                    >
                                        "\u{25B8}"
                                    </span>
                                </button>
                            }.into_any()
                        } else {
                            view! {
                                <div class="token-scope">
                                    <span class="token-value" data-mobile-test="chat-message-token-summary">
                                        {summary_label.clone()}
                                    </span>
                                </div>
                            }.into_any()
                        }}
                        {move || {
                            if !expanded.get() {
                                return None;
                            }
                            let lines = detail_data
                                .iter()
                                .map(|(label, usage)| view! {
                                    <div class="token-scope token-detail" data-mobile-test="chat-message-token-detail">
                                        <span class="token-label">{format!("{label}: ")}</span>
                                        <span class="token-value">
                                            {token_figures(usage)}
                                        </span>
                                    </div>
                                })
                                .collect::<Vec<_>>();
                            Some(view! {
                                <div class="token-details" data-mobile-test="chat-message-token-details">
                                    {lines}
                                </div>
                            })
                        }}
                    </div>
                })
            })}
        </div>
    }
}

#[component]
fn MessageToolCards(
    owner_agent_ref: AgentRef,
    tools: ArcRwSignal<Vec<ToolRequestEntry>>,
) -> impl IntoView {
    let tools = RwSignal::from(tools);
    let owner = StoredValue::new(owner_agent_ref);
    view! {
        <Show when=move || tools.with(|tools| !tools.is_empty())>
            <div class="tool-cards" data-mobile-test="chat-message-tool-cards">
                // Tool calls are only ever appended to a message, so a card's
                // position identifies it; its content is read reactively.
                <For
                    each=move || 0..tools.with(Vec::len)
                    key=|index| *index
                    children=move |index| {
                        let entry = Memo::new(move |_| tools.with(|tools| tools.get(index).cloned()));
                        let disclosures = ToolCardDisclosures::default();
                        move || entry.get().map(|entry| view! {
                            <ToolCardView
                                owner_agent_ref=owner.get_value()
                                entry=entry
                                disclosures=disclosures
                            />
                        })
                    }
                />
            </div>
        </Show>
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use crate::state::ChatMessageEntry;
    use leptos::mount::mount_to;
    use protocol::{
        ChatMessage, MessageSender, MessageTokenUsage, TokenUsage, TokenUsageUnavailableReason,
    };
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::*;
    use web_sys::HtmlElement;

    wasm_bindgen_test_configure!(run_in_browser);

    fn make_container() -> HtmlElement {
        let document = web_sys::window().unwrap().document().unwrap();
        let container = document.create_element("div").unwrap();
        document.body().unwrap().append_child(&container).unwrap();
        container.dyn_into::<HtmlElement>().unwrap()
    }

    async fn next_tick() {
        let promise = js_sys::Promise::new(&mut |resolve, _reject| {
            web_sys::window()
                .unwrap()
                .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, 0)
                .unwrap();
        });
        let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
    }

    fn usage(input: u64, output: u64) -> TokenUsage {
        TokenUsage {
            input_tokens: input,
            output_tokens: output,
            total_tokens: input + output,
            cached_prompt_tokens: None,
            cache_creation_input_tokens: None,
            reasoning_tokens: None,
        }
    }

    /// The wire shape Claude reports on a warm prompt cache: `input_tokens` is
    /// only the uncached slice; the rest of the prompt sits in
    /// `cached_prompt_tokens` + `cache_creation_input_tokens`. Figures are the
    /// issue #64 transcript record (56 / 580349 / 1462 for a 5460-token reply).
    fn cached_usage(input: u64, cached: u64, cache_writes: u64, output: u64) -> TokenUsage {
        TokenUsage {
            input_tokens: input,
            output_tokens: output,
            total_tokens: input + output,
            cached_prompt_tokens: Some(cached),
            cache_creation_input_tokens: Some(cache_writes),
            reasoning_tokens: None,
        }
    }

    fn assistant_entry(token_usage: Option<MessageTokenUsage>) -> ChatMessageEntry {
        ChatMessageEntry::new(ChatMessage {
            inline_images: Vec::new(),
            origin: None,
            message_id: None,
            timestamp: 0,
            sender: MessageSender::Assistant {
                agent: "codex".to_owned(),
            },
            content: "hello".to_owned(),
            reasoning: None,
            tool_calls: Vec::new(),
            model_info: None,
            token_usage,
            context_breakdown: None,
            images: None,
        })
    }

    fn owner_ref() -> AgentRef {
        AgentRef {
            local_host_id: crate::state::LocalHostId("host-1".to_owned()),
            agent_id: protocol::AgentId("agent-1".to_owned()),
        }
    }

    fn mount(entry: ChatMessageEntry) -> HtmlElement {
        let container = make_container();
        mount_to(container.clone(), move || {
            let state = AppState::new();
            state.push_chat_message_entry(&owner_ref(), entry.clone());
            provide_context(state);
            view! { <ChatMessageView owner_agent_ref=owner_ref() row_id=entry.row_id /> }
        })
        .forget();
        container
    }

    fn detail_count(container: &HtmlElement) -> u32 {
        container
            .query_selector_all("[data-mobile-test='chat-message-token-detail']")
            .unwrap()
            .length()
    }

    /// A message that carries all three scopes shows the REQUEST figure only by
    /// default: the turn + cumulative scopes live behind the tap-to-expand and
    /// are not rendered (not just hidden) while collapsed, so the wide
    /// cumulative figure can never dominate the row.
    #[wasm_bindgen_test]
    async fn mobile_input_origins_keep_agent_and_system_names_distinct_from_you() {
        let mut agent = assistant_entry(None);
        agent.message.sender = MessageSender::Agent {
            agent: "UI worker".to_owned(),
        };
        let mut system = assistant_entry(None);
        system.message.sender = MessageSender::System;
        let mut human = assistant_entry(None);
        human.message.sender = MessageSender::User;
        let agent = mount(agent);
        let system = mount(system);
        let human = mount(human);
        next_tick().await;
        for (container, sender) in [
            (agent, "UI worker · Agent"),
            (system, "System"),
            (human, "You"),
        ] {
            let label = container.query_selector(".sender-name").unwrap().unwrap();
            assert_eq!(label.text_content().unwrap(), sender);
        }
    }

    #[wasm_bindgen_test]
    async fn assistant_reply_displays_inline_image_and_explains_unavailable_image() {
        let mut entry = assistant_entry(None);
        entry.message.content = concat!(
            "![Tech tree](tyde-image:tree.png)\n\n",
            "![Missing screenshot](tyde-image:missing.png)"
        )
        .to_owned();
        entry.message.inline_images = vec![
            protocol::InlineChatImage {
                destination: "tyde-image:tree.png".to_owned(),
                result: Ok(protocol::ImageData {
                    media_type: "image/png".to_owned(),
                    data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC".to_owned(),
                }),
            },
            protocol::InlineChatImage {
                destination: "tyde-image:missing.png".to_owned(),
                result: Err("File not found".to_owned()),
            },
        ];
        let container = mount(entry);
        next_tick().await;

        let image: web_sys::HtmlImageElement = container
            .query_selector("img[alt='Tech tree']")
            .unwrap()
            .expect("the screenshot renders within the reply")
            .dyn_into()
            .unwrap();
        wasm_bindgen_futures::JsFuture::from(image.decode())
            .await
            .unwrap();
        assert_eq!(image.natural_width(), 1);
        assert_eq!(container.query_selector_all("img").unwrap().length(), 1);
        assert!(
            container
                .text_content()
                .unwrap()
                .contains("Missing screenshot (Image unavailable: File not found)")
        );
    }

    #[wasm_bindgen_test]
    async fn mobile_chat_shows_request_only_by_default() {
        let entry = assistant_entry(Some(
            MessageTokenUsage::request_and_turn_known(usage(4200, 1300), usage(5000, 1500))
                .with_cumulative(usage(999_000, 888_000)),
        ));
        let container = mount(entry);
        next_tick().await;

        let tokens = container
            .query_selector("[data-mobile-test='chat-message-tokens']")
            .unwrap()
            .expect("known request scope renders a token block")
            .text_content()
            .unwrap_or_default();
        assert!(
            tokens.contains("Request:")
                && tokens.contains("in:4200")
                && tokens.contains("out:1300"),
            "the request figure shows by default: {tokens}"
        );
        // Turn + cumulative must NOT be present in the DOM while collapsed.
        assert_eq!(
            detail_count(&container),
            0,
            "no detail lines are rendered by default"
        );
        assert!(
            !tokens.contains("Turn:")
                && !tokens.contains("Cumulative:")
                && !tokens.contains("999000"),
            "turn/cumulative must not show until expanded: {tokens}"
        );
        // The expand affordance is present because there are hidden scopes.
        assert!(
            container
                .query_selector("[data-mobile-test='chat-message-token-toggle']")
                .unwrap()
                .is_some(),
            "an expand affordance must be offered when turn/cumulative exist"
        );
    }

    /// Tapping the token toggle reveals the turn + cumulative scopes, each
    /// labeled — the explicit, tap-driven (not hover) details affordance.
    #[wasm_bindgen_test]
    async fn mobile_chat_expands_to_reveal_turn_and_cumulative() {
        let entry = assistant_entry(Some(
            MessageTokenUsage::request_and_turn_known(usage(4200, 1300), usage(5000, 1500))
                .with_cumulative(usage(999_000, 888_000)),
        ));
        let container = mount(entry);
        next_tick().await;

        let toggle = container
            .query_selector("[data-mobile-test='chat-message-token-toggle']")
            .unwrap()
            .expect("expand affordance present")
            .dyn_into::<HtmlElement>()
            .unwrap();
        assert_eq!(
            toggle.get_attribute("aria-expanded").as_deref(),
            Some("false"),
            "collapsed by default"
        );

        toggle.click();
        next_tick().await;

        assert_eq!(
            toggle.get_attribute("aria-expanded").as_deref(),
            Some("true"),
            "tapping the toggle expands the details"
        );
        assert_eq!(
            detail_count(&container),
            2,
            "turn + cumulative reveal on expand"
        );
        let tokens = container
            .query_selector("[data-mobile-test='chat-message-tokens']")
            .unwrap()
            .unwrap()
            .text_content()
            .unwrap_or_default();
        assert!(
            tokens.contains("Turn:") && tokens.contains("in:5000") && tokens.contains("out:1500"),
            "turn scope revealed on expand: {tokens}"
        );
        assert!(
            tokens.contains("Cumulative:")
                && tokens.contains("in:999000")
                && tokens.contains("out:888000"),
            "cumulative scope revealed on expand: {tokens}"
        );
    }

    /// A request-only message shows just the request line with NO expand
    /// affordance — turn/cumulative are unavailable, so there is nothing to
    /// reveal and no fake zeros appear.
    #[wasm_bindgen_test]
    async fn mobile_chat_request_only_has_no_expand_affordance() {
        let entry = assistant_entry(Some(MessageTokenUsage::request_known(usage(4200, 1300))));
        let container = mount(entry);
        next_tick().await;

        let tokens = container
            .query_selector("[data-mobile-test='chat-message-tokens']")
            .unwrap()
            .expect("request scope renders a token block")
            .text_content()
            .unwrap_or_default();
        assert!(
            tokens.contains("Request:") && tokens.contains("in:4200"),
            "request scope is shown: {tokens}"
        );
        assert!(
            !tokens.contains("Turn:") && !tokens.contains("Cumulative:"),
            "unavailable scopes must be omitted, not shown: {tokens}"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-message-token-toggle']")
                .unwrap()
                .is_none(),
            "no expand affordance when there are no hidden scopes"
        );
        assert_eq!(detail_count(&container), 0, "no detail lines exist");
    }

    /// The input figure is the whole prompt the model read — uncached input
    /// plus cache hits plus cache writes — the same sum desktop renders. A
    /// warm-cache Claude request must never read `in:56` on mobile (#64), in
    /// the default request line or in the expanded turn line. Both lines break
    /// out cached and reasoning tokens, omitting a zero or unreported part.
    #[wasm_bindgen_test]
    async fn mobile_chat_input_figure_includes_cached_prompt_tokens() {
        let entry = assistant_entry(Some(MessageTokenUsage::request_and_turn_known(
            TokenUsage {
                reasoning_tokens: Some(1200),
                ..cached_usage(56, 580_349, 1_462, 5460)
            },
            TokenUsage {
                reasoning_tokens: Some(0),
                ..cached_usage(120, 1_160_698, 2_924, 9000)
            },
        )));
        let container = mount(entry);
        next_tick().await;

        let summary = container
            .query_selector("[data-mobile-test='chat-message-token-summary']")
            .unwrap()
            .expect("request scope renders a summary")
            .text_content()
            .unwrap_or_default();
        assert_eq!(
            summary, "Request: in:581867 (cached 580349) out:5460 (reasoning 1200)",
            "request input must count cached prompt tokens"
        );

        container
            .query_selector("[data-mobile-test='chat-message-token-toggle']")
            .unwrap()
            .expect("turn scope offers an expand affordance")
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;

        let detail = container
            .query_selector("[data-mobile-test='chat-message-token-detail']")
            .unwrap()
            .expect("turn scope renders a detail line on expand")
            .text_content()
            .unwrap_or_default();
        assert_eq!(
            detail, "Turn: in:1163742 (cached 1160698) out:9000",
            "turn input must count cached prompt tokens"
        );
    }

    /// A fully-unavailable usage (backend reported nothing) renders no token
    /// block at all — never a fake-zero figure.
    #[wasm_bindgen_test]
    async fn mobile_chat_unavailable_renders_no_fake_zero() {
        let entry = assistant_entry(Some(MessageTokenUsage::unavailable(
            TokenUsageUnavailableReason::BackendDidNotReport,
        )));
        let container = mount(entry);
        next_tick().await;

        assert!(
            container
                .query_selector("[data-mobile-test='chat-message-tokens']")
                .unwrap()
                .is_none(),
            "an all-unavailable usage must not render a token block"
        );
        let body = container.text_content().unwrap_or_default();
        assert!(
            !body.contains("in:0 out:0"),
            "must not show a fake-zero token figure: {body}"
        );
    }

    #[wasm_bindgen_test]
    async fn mobile_compaction_marker_is_one_silent_non_message_row() {
        let container = make_container();
        let event = protocol::ContextCompactionTimelineEvent {
            marker_id: protocol::CompactionObservationId("marker-1".to_owned()),
            operation_id: None,
            trigger: protocol::CompactionTrigger::BackendAutomatic,
            method: protocol::CompactionMethod::BackendAutomatic,
            backend_kind: protocol::BackendKind::Claude,
            provider_session_id: None,
            status: protocol::ContextCompactionTimelineStatus::Completed,
            mutation: protocol::CompactionMutation::Completed,
            metrics: protocol::CompactionMetrics {
                before_tokens: Some(384_168),
                after_tokens: Some(12_518),
                ..Default::default()
            },
            message: None,
            timestamp: 1,
        };
        let _handle = mount_to(container.clone(), move || {
            view! { <ContextCompactionMarkerView event=event.clone() /> }
        });
        next_tick().await;

        let rows = container
            .query_selector_all("[data-mobile-test='chat-compaction-marker']")
            .unwrap();
        assert_eq!(rows.length(), 1, "one marker event renders one row");
        let marker = rows.item(0).unwrap().dyn_into::<HtmlElement>().unwrap();
        assert!(marker.get_attribute("role").is_none());
        assert!(marker.get_attribute("aria-live").is_none());
        assert!(
            marker
                .query_selector("[data-mobile-test^='chat-message-']")
                .unwrap()
                .is_none(),
            "the marker must not render as a message bubble"
        );
        let text = marker.text_content().unwrap_or_default();
        assert!(text.contains("384.2k → 12.5k tokens"), "{text}");
        assert!(
            text.contains("384,168 tokens") && text.contains("12,518 tokens"),
            "accessible text keeps full token counts: {text}"
        );
    }

    #[wasm_bindgen_test]
    async fn mobile_compaction_marker_preserves_partial_noncontradictory_metrics() {
        let container = make_container();
        let partial = protocol::ContextCompactionTimelineEvent {
            marker_id: protocol::CompactionObservationId("marker-partial".to_owned()),
            operation_id: None,
            trigger: protocol::CompactionTrigger::BackendAutomatic,
            method: protocol::CompactionMethod::BackendAutomatic,
            backend_kind: protocol::BackendKind::Claude,
            provider_session_id: None,
            status: protocol::ContextCompactionTimelineStatus::Completed,
            mutation: protocol::CompactionMutation::Completed,
            metrics: protocol::CompactionMetrics {
                before_tokens: Some(384_168),
                after_tokens: None,
                ..Default::default()
            },
            message: None,
            timestamp: 1,
        };
        let defensive = protocol::ContextCompactionTimelineEvent {
            marker_id: protocol::CompactionObservationId("marker-defensive".to_owned()),
            status: protocol::ContextCompactionTimelineStatus::Failed,
            mutation: protocol::CompactionMutation::NotObserved,
            metrics: protocol::CompactionMetrics {
                before_tokens: Some(384_168),
                after_tokens: Some(12_518),
                ..Default::default()
            },
            ..partial.clone()
        };
        let _handle = mount_to(container.clone(), move || {
            view! {
                <ContextCompactionMarkerView event=partial.clone() />
                <ContextCompactionMarkerView event=defensive.clone() />
            }
        });
        next_tick().await;

        let rows = container
            .query_selector_all("[data-mobile-test='chat-compaction-marker']")
            .unwrap();
        let partial_text = rows.item(0).unwrap().text_content().unwrap_or_default();
        assert!(
            partial_text.contains("from 384.2k tokens"),
            "{partial_text}"
        );
        assert!(
            partial_text.contains("from 384,168 tokens"),
            "accessible text preserves the known full count: {partial_text}"
        );
        let defensive_text = rows.item(1).unwrap().text_content().unwrap_or_default();
        assert_eq!(
            defensive_text,
            "Compaction failed. Context is unchanged.Compaction failed. Context is unchanged.",
            "NotObserved failure must not claim token counts changed"
        );
    }
}
