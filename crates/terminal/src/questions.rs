use std::time::Duration;

use hypersession_core::{DispatchMode, PendingQuestion, QuestionItem, QuestionOption, AgentCli};
pub use hypersession_core::{
    AnswerDeliveryMethod, AnswerQuestionResult, MatchedOption, QuestionAnswerInput,
};

use crate::adapters::{AgentTarget, dispatch_agy, dispatch_omp};
use crate::transport::{TerminalTransport, TransportError};

const QUESTION_SCREEN_LINES: usize = 40;
pub const DEFAULT_QUESTION_SETTLE_DELAY: Duration = Duration::from_millis(120);


/// Parses a 1-based option index such as `"1"`, `"2."`, `"option 2"`, or `"#3"`.
fn parse_one_based_index(answer: &str) -> Option<usize> {
    let trimmed = answer.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lowered = trimmed.to_ascii_lowercase();
    let candidate = if let Some(rest) = lowered.strip_prefix("option") {
        rest.trim()
    } else if let Some(rest) = lowered.strip_prefix('#') {
        rest.trim()
    } else {
        lowered.as_str()
    };
    let digits = candidate
        .trim_end_matches(['.', ')', ':'])
        .trim();
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let idx: usize = digits.parse().ok()?;
    (idx >= 1).then_some(idx)
}

/// Returns `true` if a `QuestionOption` represents an explicit "Other" / free-text choice.
pub fn is_other_option(option: &QuestionOption) -> bool {
    let id = option.id.trim().to_ascii_lowercase();
    let label = option.label.trim().to_ascii_lowercase();
    id == "other"
        || label == "other"
        || label.starts_with("other ")
        || label.starts_with("other(")
        || label.starts_with("other:")
        || label.starts_with("other…")
        || label.starts_with("other...")
}

/// Matches a spoken/text answer against `item.options`:
/// 1. 1-based numeric index (`"1"`, `"option 2"`, `"#3"`)
/// 2. Exact label or id match
/// 3. Case-insensitive label or id match
/// 4. Unambiguous case-insensitive substring match against label or id
pub fn match_item_option(item: &QuestionItem, answer: &str) -> Option<MatchedOption> {
    let trimmed = answer.trim();
    if trimmed.is_empty() || item.options.is_empty() {
        return None;
    }

    if let Some(idx) = parse_one_based_index(trimmed) {
        let opt = item.options.get(idx - 1)?;
        return Some(MatchedOption {
            index: idx,
            option: opt.clone(),
        });
    }

    if let Some((pos, opt)) = item
        .options
        .iter()
        .enumerate()
        .find(|(_, o)| o.label.trim() == trimmed || o.id.trim() == trimmed)
    {
        return Some(MatchedOption {
            index: pos + 1,
            option: opt.clone(),
        });
    }

    let lowered = trimmed.to_ascii_lowercase();
    if let Some((pos, opt)) = item.options.iter().enumerate().find(|(_, o)| {
        o.label.trim().to_ascii_lowercase() == lowered
            || o.id.trim().to_ascii_lowercase() == lowered
    }) {
        return Some(MatchedOption {
            index: pos + 1,
            option: opt.clone(),
        });
    }

    let mut matches = item.options.iter().enumerate().filter(|(_, o)| {
        o.label.to_ascii_lowercase().contains(&lowered)
            || o.id.to_ascii_lowercase().contains(&lowered)
    });
    let (pos, opt) = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(MatchedOption {
        index: pos + 1,
        option: opt.clone(),
    })
}

/// Matches a spoken/text answer against the current active item of `question`.
pub fn match_question_option(question: &PendingQuestion, answer: &str) -> Option<MatchedOption> {
    let item = question.current_item()?;
    match_item_option(&item, answer)
}

fn split_multi_answer_segments(text: &str) -> Vec<String> {
    let mut parts = vec![text.to_string()];
    for delim in [",", ";", " and ", " et "] {
        let mut next = Vec::new();
        for part in parts {
            // Case-insensitive split for word delimiters.
            let lower = part.to_ascii_lowercase();
            let mut start = 0usize;
            while let Some(rel) = lower[start..].find(delim) {
                let idx = start + rel;
                next.push(part[start..idx].to_string());
                start = idx + delim.len();
            }
            next.push(part[start..].to_string());
        }
        parts = next;
    }
    parts
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Resolves one or more non-"Other" options for a `QuestionItem`.
/// Returns an empty vector when the answer should be routed to free-text "Other".
pub fn match_item_multi_options(
    item: &QuestionItem,
    input: &QuestionAnswerInput,
) -> Vec<MatchedOption> {
    if !input.options.is_empty() {
        let mut indices = input.options.clone();
        indices.sort_unstable();
        indices.dedup();
        let mut matched = Vec::with_capacity(indices.len());
        for idx in indices {
            if idx == 0 {
                return Vec::new();
            }
            let Some(opt) = item.options.get(idx - 1) else {
                return Vec::new();
            };
            if is_other_option(opt) {
                return Vec::new();
            }
            matched.push(MatchedOption {
                index: idx,
                option: opt.clone(),
            });
        }
        return matched;
    }

    let trimmed = input.text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    if let Some(single) = match_item_option(item, trimmed)
        && !is_other_option(&single.option)
    {
        return vec![single];
    }

    if item.multi_select {
        let segments = split_multi_answer_segments(trimmed);
        if segments.len() >= 2 {
            let mut matched = Vec::with_capacity(segments.len());
            for seg in segments {
                let Some(m) = match_item_option(item, &seg) else {
                    return Vec::new();
                };
                if is_other_option(&m.option) {
                    return Vec::new();
                }
                matched.push(m);
            }
            matched.sort_by_key(|m| m.index);
            matched.dedup_by_key(|m| m.index);
            return matched;
        }
    }

    Vec::new()
}

/// Checks whether `item`'s selector-marked option lines appear on screen.
fn screen_shows_item_options(screen_text: &str, item: &QuestionItem) -> bool {
    if item.options.len() < 2 {
        return false;
    }
    let screen_lower = screen_text.to_ascii_lowercase();
    let matching_lines = item
        .options
        .iter()
        .filter(|opt| {
            let label = opt.label.trim().to_ascii_lowercase();
            if label.is_empty() {
                return false;
            }
            screen_lower.lines().any(|line| {
                let trimmed = line.trim_start();
                let has_selector = trimmed.starts_with('>')
                    || trimmed.starts_with('›')
                    || trimmed.starts_with('❯')
                    || trimmed.starts_with('●')
                    || trimmed.starts_with("(*)")
                    || trimmed.starts_with("[ ]")
                    || trimmed.starts_with("[x]")
                    || trimmed.starts_with("1.")
                    || trimmed.starts_with("2.")
                    || trimmed.starts_with("3.")
                    || trimmed.starts_with("4.");
                has_selector && trimmed.contains(&label)
            })
        })
        .count();
    matching_lines >= 2
}

/// Checks whether the captured terminal screen text still appears to display `item`.
pub fn screen_shows_item(screen_text: &str, item: &QuestionItem) -> bool {
    let screen_lower = screen_text.to_ascii_lowercase();
    let trimmed_q = item.question.trim();
    if !trimmed_q.is_empty() {
        let q_lower = trimmed_q.to_ascii_lowercase();
        if screen_lower.contains(&q_lower) {
            return true;
        }
        // Check a distinctive leading snippet in case the TUI wrapped the question text.
        let prefix: String = q_lower.chars().take(32).collect();
        if prefix.len() >= 16 && screen_lower.contains(&prefix) {
            return true;
        }
    }
    // Check if multiple numbered option labels remain rendered together on screen.
    screen_shows_item_options(screen_text, item)
}

/// Observed state of a `PendingQuestion` on the Agent's terminal screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreenQuestionState {
    /// The terminal is currently displaying question item at 0-based index `usize`.
    ShowingItem(usize),
    /// The terminal is displaying the final multi-question Review / Submit screen.
    ShowingSubmitConfirmation,
    /// None of the question items or submit confirmation screen are visible.
    Dismissed,
}

/// Detects which question item (or submit confirmation, or dismissed state) is currently
/// rendered on the Agent's terminal screen. Prefers active selector-marked options over
/// plain question text so scrollback lines from earlier questions do not shadow the active item.
pub fn detect_screen_question_state(
    screen_text: &str,
    question: &PendingQuestion,
) -> ScreenQuestionState {
    if question.is_multi_question() && screen_shows_submit_confirmation(screen_text) {
        return ScreenQuestionState::ShowingSubmitConfirmation;
    }
    let items = question.effective_questions();
    // Pass 1: selector-marked options from current_index onward (latest match wins).
    for idx in (question.current_index..items.len()).rev() {
        if screen_shows_item_options(screen_text, &items[idx]) {
            return ScreenQuestionState::ShowingItem(idx);
        }
    }
    // Pass 2: full question text / prefix / options from current_index onward.
    for idx in (question.current_index..items.len()).rev() {
        if screen_shows_item(screen_text, &items[idx]) {
            return ScreenQuestionState::ShowingItem(idx);
        }
    }
    // Pass 3: check earlier items in case the user navigated backward manually.
    for idx in (0..question.current_index).rev() {
        let item = &items[idx];
        let matched = if !item.options.is_empty() {
            screen_shows_item_options(screen_text, item)
        } else {
            screen_shows_item(screen_text, item)
        };
        if matched {
            return ScreenQuestionState::ShowingItem(idx);
        }
    }
    ScreenQuestionState::Dismissed
}

/// Captures the Agent's Kitty screen and detects the current `PendingQuestion` state.
/// Returns `None` if Kitty target info is missing, screen capture fails, or the screen is blank.
pub async fn inspect_agent_question_screen(
    transport: &dyn TerminalTransport,
    target: AgentTarget<'_>,
    question: &PendingQuestion,
) -> Option<ScreenQuestionState> {
    let (sock, wid) = target.require_kitty().ok()?;
    let screen = transport
        .get_text(sock, wid, QUESTION_SCREEN_LINES)
        .await
        .ok()?;
    if screen.trim().is_empty() {
        return None;
    }
    Some(detect_screen_question_state(&screen, question))
}

/// Checks whether the captured terminal screen text still appears to display the
/// active question prompt/overlay.
pub fn screen_shows_question(screen_text: &str, question: &PendingQuestion) -> bool {
    let Some(item) = question.current_item() else {
        return false;
    };
    screen_shows_item(screen_text, &item)
}

/// Checks whether the captured terminal screen shows a final multi-question Review / Submit
/// confirmation screen requiring an extra `Enter` keypress to submit all answers.
pub fn screen_shows_submit_confirmation(screen_text: &str) -> bool {
    let lower = screen_text.to_ascii_lowercase();
    const PHRASES: &[&str] = &[
        "submit answers",
        "submit all",
        "ready to submit",
        "press enter to submit",
        "confirm answers",
        "confirm and submit",
        "review your answers",
        "review answers",
    ];
    if PHRASES.iter().any(|p| lower.contains(p)) {
        return true;
    }
    lower.lines().any(|line| {
        let trimmed = line.trim_start();
        let has_marker = trimmed.starts_with('>')
            || trimmed.starts_with('›')
            || trimmed.starts_with('❯')
            || trimmed.starts_with('●')
            || trimmed.starts_with('✓')
            || trimmed.starts_with('→')
            || trimmed.starts_with('[');
        has_marker
            && (trimmed.contains("submit")
                || trimmed.contains("soumettre")
                || trimmed.contains("envoyer"))
    })
}

/// Moves the TUI selector down `index - 1` rows and presses `Enter`.
async fn select_option_by_index(
    transport: &dyn TerminalTransport,
    socket: &str,
    window_id: u64,
    one_based_index: usize,
) -> Result<(), TransportError> {
    for _ in 0..one_based_index.saturating_sub(1) {
        transport.send_key(socket, window_id, &["Down"]).await?;
    }
    transport.send_key(socket, window_id, &["Enter"]).await
}

fn find_explicit_other_option_in_item(item: &QuestionItem) -> Option<MatchedOption> {
    item.options
        .iter()
        .enumerate()
        .find(|(_, o)| is_other_option(o))
        .map(|(pos, opt)| MatchedOption {
            index: pos + 1,
            option: opt.clone(),
        })
}

fn format_recorded_answer(
    matched_options: &[MatchedOption],
    matched_option: Option<&MatchedOption>,
    answer_text: &str,
) -> String {
    if !matched_options.is_empty() {
        return matched_options
            .iter()
            .map(|m| m.option.label.clone())
            .collect::<Vec<_>>()
            .join(", ");
    }
    if let Some(m) = matched_option {
        return m.option.label.clone();
    }
    answer_text.trim().to_string()
}

fn format_fallback_answers(
    items: &[QuestionItem],
    previous_answered: &[String],
    batch_answers: &[(usize, String)],
) -> String {
    if items.len() <= 1 {
        let q_text = items
            .first()
            .map(|it| it.question.trim())
            .unwrap_or("");
        let ans_text = batch_answers
            .first()
            .map(|(_, a)| a.as_str())
            .unwrap_or("");
        return if q_text.is_empty() {
            ans_text.to_string()
        } else {
            format!("Answer to \"{q_text}\": {ans_text}")
        };
    }

    let mut lines = Vec::new();
    for (idx, prev) in previous_answered.iter().enumerate() {
        let q_text = items
            .get(idx)
            .map(|it| it.question.trim())
            .unwrap_or("Question");
        lines.push(format!("{}. {q_text}: {prev}", idx + 1));
    }
    for (idx, ans) in batch_answers {
        let q_text = items
            .get(*idx)
            .map(|it| it.question.trim())
            .unwrap_or("Question");
        lines.push(format!("{}. {q_text}: {ans}", idx + 1));
    }
    lines.join("\n")
}

async fn send_item_answer_keys(
    transport: &dyn TerminalTransport,
    sock: &str,
    wid: u64,
    item: &QuestionItem,
    input: &QuestionAnswerInput,
) -> Result<(Option<MatchedOption>, Vec<MatchedOption>, bool, AnswerDeliveryMethod), TransportError> {
    let trimmed = input.text.trim();

    if item.multi_select {
        let matched_list = match_item_multi_options(item, input);
        if !matched_list.is_empty() {
            let mut cursor = 1usize;
            for m in &matched_list {
                let downs = m.index.saturating_sub(cursor);
                for _ in 0..downs {
                    transport.send_key(sock, wid, &["Down"]).await?;
                }
                transport.send_key(sock, wid, &["Space"]).await?;
                cursor = m.index;
            }
            transport.send_key(sock, wid, &["Enter"]).await?;
            return Ok((
                matched_list.first().cloned(),
                matched_list,
                false,
                AnswerDeliveryMethod::OptionKeypress,
            ));
        }

        let explicit_other = find_explicit_other_option_in_item(item);
        let other_index = explicit_other
            .as_ref()
            .map(|m| m.index)
            .unwrap_or(item.options.len() + 1);
        select_option_by_index(transport, sock, wid, other_index).await?;
        transport.send_text(sock, wid, trimmed, true).await?;
        transport.send_key(sock, wid, &["Enter"]).await?;
        return Ok((
            explicit_other,
            Vec::new(),
            true,
            AnswerDeliveryMethod::OtherBracketedPaste,
        ));
    }

    // Single-select question.
    let explicit_opt = input
        .options
        .first()
        .copied()
        .and_then(|idx| {
            let opt = item.options.get(idx.checked_sub(1)?)?;
            Some(MatchedOption {
                index: idx,
                option: opt.clone(),
            })
        });
    let matched = explicit_opt.or_else(|| match_item_option(item, trimmed));

    match matched {
        Some(m) if !is_other_option(&m.option) => {
            select_option_by_index(transport, sock, wid, m.index).await?;
            Ok((Some(m), Vec::new(), false, AnswerDeliveryMethod::OptionKeypress))
        }
        Some(m) => {
            select_option_by_index(transport, sock, wid, m.index).await?;
            transport.send_text(sock, wid, trimmed, true).await?;
            transport.send_key(sock, wid, &["Enter"]).await?;
            Ok((
                Some(m),
                Vec::new(),
                true,
                AnswerDeliveryMethod::OtherBracketedPaste,
            ))
        }
        None => {
            let explicit_other = find_explicit_other_option_in_item(item);
            let other_index = explicit_other
                .as_ref()
                .map(|m| m.index)
                .unwrap_or(item.options.len() + 1);
            select_option_by_index(transport, sock, wid, other_index).await?;
            transport.send_text(sock, wid, trimmed, true).await?;
            transport.send_key(sock, wid, &["Enter"]).await?;
            Ok((
                explicit_other,
                Vec::new(),
                true,
                AnswerDeliveryMethod::OtherBracketedPaste,
            ))
        }
    }
}

async fn read_screen_after_settle(
    transport: &dyn TerminalTransport,
    sock: &str,
    wid: u64,
    settle_delay: Duration,
) -> Option<String> {
    if settle_delay > Duration::ZERO {
        tokio::time::sleep(settle_delay).await;
    }
    transport.get_text(sock, wid, QUESTION_SCREEN_LINES).await.ok()
}

/// Answers one or more consecutive clarifying questions on `agy` (`ask_question`) or `omp` (`ask`)
/// starting at `question.current_index`, with configurable settle delay between keypress and
/// screen verification, multi-select checkbox toggling, Review/Submit confirmation detection, and
/// `Escape` + full-answers `Dispatch` fallback if the TUI remains stuck.
pub async fn answer_agent_questions_with_delay(
    transport: &dyn TerminalTransport,
    cli: AgentCli,
    target: AgentTarget<'_>,
    question: &PendingQuestion,
    answers: &[QuestionAnswerInput],
    settle_delay: Duration,
) -> Result<AnswerQuestionResult, TransportError> {
    let (sock, wid) = target.require_kitty()?;
    let items = question.effective_questions();
    if answers.is_empty() {
        return Err(TransportError::Other(
            "at least one answer is required".to_string(),
        ));
    }
    if question.current_index + answers.len() > items.len() {
        return Err(TransportError::Other(format!(
            "too many answers ({}) for {} remaining question(s)",
            answers.len(),
            items.len().saturating_sub(question.current_index)
        )));
    }

    let is_multi_question = items.len() > 1;
    let mut last_matched: Option<MatchedOption> = None;
    let mut last_matched_list: Vec<MatchedOption> = Vec::new();
    let mut last_used_other = false;
    let mut last_method = AnswerDeliveryMethod::OptionKeypress;
    let mut confirmed_submit = false;
    let mut recorded_batch: Vec<(usize, String)> = Vec::with_capacity(answers.len());

    for (step_offset, ans) in answers.iter().enumerate() {
        let idx = question.current_index + step_offset;
        let item = &items[idx];
        let next_item = items.get(idx + 1);
        let is_final_question = idx + 1 == items.len();

        let (matched, matched_list, used_other, method) =
            send_item_answer_keys(transport, sock, wid, item, ans).await?;
        let recorded_text = format_recorded_answer(&matched_list, matched.as_ref(), &ans.text);
        recorded_batch.push((idx, recorded_text));

        last_matched = matched;
        last_matched_list = matched_list;
        last_used_other = used_other;
        last_method = method;

        // First screen check (plus one retry when settle_delay > 0 and still stuck).
        let mut screen_opt = read_screen_after_settle(transport, sock, wid, settle_delay).await;
        let mut accepted = false;

        for attempt in 0..=usize::from(settle_delay > Duration::ZERO) {
            let Some(screen) = screen_opt.as_deref() else {
                break;
            };

            if !is_final_question {
                if let Some(next) = next_item
                    && screen_shows_item(screen, next)
                {
                    accepted = true;
                    break;
                }
                if !screen_shows_item(screen, item) {
                    accepted = true;
                    break;
                }
            } else {
                // Check Submit/Review confirmation BEFORE checking item text, because a Review
                // screen may echo the final question's text as a summary line.
                if is_multi_question && screen_shows_submit_confirmation(screen) {
                    transport.send_key(sock, wid, &["Enter"]).await?;
                    confirmed_submit = true;
                    let after_submit =
                        read_screen_after_settle(transport, sock, wid, settle_delay).await;
                    accepted = match after_submit.as_deref() {
                        Some(s) => {
                            !screen_shows_item(s, item) && !screen_shows_submit_confirmation(s)
                        }
                        None => false,
                    };
                    break;
                }
                if !screen_shows_item(screen, item) {
                    accepted = true;
                    break;
                }
            }

            if attempt == 0 && settle_delay > Duration::ZERO {
                screen_opt = read_screen_after_settle(transport, sock, wid, settle_delay).await;
            }
        }

        if !accepted {
            // Include any remaining unanswered items only if already answered; here we include
            // all previous + batch answers so the Agent receives everything in one Dispatch.
            for (rem_offset, rem_ans) in answers.iter().enumerate().skip(step_offset + 1) {
                let rem_idx = question.current_index + rem_offset;
                let rem_item = &items[rem_idx];
                let rem_matched = match_item_multi_options(rem_item, rem_ans);
                let rem_first = rem_matched.first().cloned().or_else(|| {
                    rem_ans
                        .options
                        .first()
                        .copied()
                        .and_then(|i| {
                            rem_item.options.get(i.checked_sub(1)?).map(|o| MatchedOption {
                                index: i,
                                option: o.clone(),
                            })
                        })
                        .or_else(|| match_item_option(rem_item, &rem_ans.text))
                });
                let rec = format_recorded_answer(&rem_matched, rem_first.as_ref(), &rem_ans.text);
                recorded_batch.push((rem_idx, rec));
            }

            transport.send_key(sock, wid, &["Escape"]).await?;
            let fallback_text =
                format_fallback_answers(&items, &question.answered, &recorded_batch);
            match cli {
                AgentCli::Agy => {
                    dispatch_agy(transport, target, &fallback_text, DispatchMode::Queue).await?;
                }
                AgentCli::Omp => {
                    dispatch_omp(transport, target, &fallback_text, DispatchMode::Queue).await?;
                }
            }

            return Ok(AnswerQuestionResult {
                matched_option: last_matched,
                matched_options: last_matched_list,
                used_other: last_used_other,
                used_fallback: true,
                delivery_method: AnswerDeliveryMethod::EscapeDispatchFallback,
                answered_count: items.len().saturating_sub(question.current_index),
                remaining_count: 0,
                confirmed_submit,
            });
        }
    }

    Ok(AnswerQuestionResult {
        matched_option: last_matched,
        matched_options: last_matched_list,
        used_other: last_used_other,
        used_fallback: false,
        delivery_method: last_method,
        answered_count: answers.len(),
        remaining_count: items
            .len()
            .saturating_sub(question.current_index + answers.len()),
        confirmed_submit,
    })
}

/// Answers one or more consecutive clarifying questions using `DEFAULT_QUESTION_SETTLE_DELAY`.
pub async fn answer_agent_questions_with_cli(
    transport: &dyn TerminalTransport,
    cli: AgentCli,
    target: AgentTarget<'_>,
    question: &PendingQuestion,
    answers: &[QuestionAnswerInput],
) -> Result<AnswerQuestionResult, TransportError> {
    answer_agent_questions_with_delay(
        transport,
        cli,
        target,
        question,
        answers,
        DEFAULT_QUESTION_SETTLE_DELAY,
    )
    .await
}

/// Answers a single structured clarifying question (`agy` `ask_question` or `omp` `ask`) via Kitty
/// TUI interaction with zero settle delay (suitable for synchronous mock-transport tests),
/// checking via screen text that the prompt dismissed, and falling back to `Escape` followed by a
/// normal Dispatch if the prompt remains on screen.
pub async fn answer_agent_question_with_cli(
    transport: &dyn TerminalTransport,
    cli: AgentCli,
    target: AgentTarget<'_>,
    question: &PendingQuestion,
    answer: &str,
) -> Result<AnswerQuestionResult, TransportError> {
    let input = [QuestionAnswerInput::text(answer)];
    answer_agent_questions_with_delay(transport, cli, target, question, &input, Duration::ZERO).await
}

/// Answers an `agy` `ask_question` prompt over Kitty with `Escape` + `dispatch_agy` fallback.
pub async fn answer_agy_question(
    transport: &dyn TerminalTransport,
    target: AgentTarget<'_>,
    question: &PendingQuestion,
    answer: &str,
) -> Result<AnswerQuestionResult, TransportError> {
    answer_agent_question_with_cli(transport, AgentCli::Agy, target, question, answer).await
}

/// Answers an `omp` `ask` prompt over Kitty with `Escape` + `dispatch_omp` fallback.
pub async fn answer_omp_question(
    transport: &dyn TerminalTransport,
    target: AgentTarget<'_>,
    question: &PendingQuestion,
    answer: &str,
) -> Result<AnswerQuestionResult, TransportError> {
    answer_agent_question_with_cli(transport, AgentCli::Omp, target, question, answer).await
}
