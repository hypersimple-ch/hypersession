use hypersession_core::{DispatchMode, PendingQuestion, QuestionOption, WorkerCli};
use serde::{Deserialize, Serialize};

use crate::adapters::{WorkerTarget, dispatch_agy, dispatch_omp};
use crate::transport::{TerminalTransport, TransportError};

const QUESTION_SCREEN_LINES: usize = 40;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchedOption {
    /// 1-based option index as shown in the CLI TUI prompt.
    pub index: usize,
    pub option: QuestionOption,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnswerDeliveryMethod {
    OptionKeypress,
    OtherBracketedPaste,
    EscapeDispatchFallback,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerQuestionResult {
    pub matched_option: Option<MatchedOption>,
    pub used_other: bool,
    pub used_fallback: bool,
    pub delivery_method: AnswerDeliveryMethod,
}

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

/// Matches a spoken/text answer against `question.options`:
/// 1. 1-based numeric index (`"1"`, `"option 2"`, `"#3"`)
/// 2. Exact label or id match
/// 3. Case-insensitive label or id match
/// 4. Unambiguous case-insensitive substring match against label or id
pub fn match_question_option(question: &PendingQuestion, answer: &str) -> Option<MatchedOption> {
    let trimmed = answer.trim();
    if trimmed.is_empty() || question.options.is_empty() {
        return None;
    }

    if let Some(idx) = parse_one_based_index(trimmed) {
        let opt = question.options.get(idx - 1)?;
        return Some(MatchedOption {
            index: idx,
            option: opt.clone(),
        });
    }

    if let Some((pos, opt)) = question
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
    if let Some((pos, opt)) = question.options.iter().enumerate().find(|(_, o)| {
        o.label.trim().to_ascii_lowercase() == lowered
            || o.id.trim().to_ascii_lowercase() == lowered
    }) {
        return Some(MatchedOption {
            index: pos + 1,
            option: opt.clone(),
        });
    }

    let mut matches = question.options.iter().enumerate().filter(|(_, o)| {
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

/// Checks whether the captured terminal screen text still appears to display the
/// active question prompt/overlay.
pub fn screen_shows_question(screen_text: &str, question: &PendingQuestion) -> bool {
    let screen_lower = screen_text.to_ascii_lowercase();
    let trimmed_q = question.question.trim();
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
    if question.options.len() >= 2 {
        let matching_lines = question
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
        if matching_lines >= 2 {
            return true;
        }
    }
    false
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

fn find_explicit_other_option(question: &PendingQuestion) -> Option<MatchedOption> {
    question
        .options
        .iter()
        .enumerate()
        .find(|(_, o)| is_other_option(o))
        .map(|(pos, opt)| MatchedOption {
            index: pos + 1,
            option: opt.clone(),
        })
}

fn format_fallback_answer(
    question: &PendingQuestion,
    matched_option: Option<&MatchedOption>,
    answer: &str,
) -> String {
    let trimmed = answer.trim();
    match matched_option {
        Some(m) => {
            if question.question.trim().is_empty() {
                m.option.label.clone()
            } else {
                format!("Answer to \"{}\": {}", question.question.trim(), m.option.label)
            }
        }
        None => {
            if question.question.trim().is_empty() {
                trimmed.to_string()
            } else {
                format!("Answer to \"{}\": {trimmed}", question.question.trim())
            }
        }
    }
}

/// Answers a structured clarifying question (`agy` `ask_question` or `omp` `ask`) via Kitty TUI
/// interaction, checks via screen text that the prompt dismissed, and falls back to `Escape`
/// followed by a normal Dispatch if the prompt remains on screen.
pub async fn answer_worker_question_with_cli(
    transport: &dyn TerminalTransport,
    cli: WorkerCli,
    target: WorkerTarget<'_>,
    question: &PendingQuestion,
    answer: &str,
) -> Result<AnswerQuestionResult, TransportError> {
    let (sock, wid) = target.require_kitty()?;
    let trimmed = answer.trim();
    let matched = match_question_option(question, trimmed);

    let (result_matched, used_other, initial_method) = match matched {
        Some(m) if !is_other_option(&m.option) => {
            select_option_by_index(transport, sock, wid, m.index).await?;
            (Some(m), false, AnswerDeliveryMethod::OptionKeypress)
        }
        Some(m) => {
            // User explicitly selected the "Other" option: select it, paste answer if any, submit.
            select_option_by_index(transport, sock, wid, m.index).await?;
            transport.send_text(sock, wid, trimmed, true).await?;
            transport.send_key(sock, wid, &["Enter"]).await?;
            (Some(m), true, AnswerDeliveryMethod::OtherBracketedPaste)
        }
        None => {
            // Free-text answer: choose explicit "Other" option if present, otherwise trailing slot.
            let explicit_other = find_explicit_other_option(question);
            let other_index = explicit_other
                .as_ref()
                .map(|m| m.index)
                .unwrap_or(question.options.len() + 1);
            select_option_by_index(transport, sock, wid, other_index).await?;
            transport.send_text(sock, wid, trimmed, true).await?;
            transport.send_key(sock, wid, &["Enter"]).await?;
            (
                explicit_other,
                true,
                AnswerDeliveryMethod::OtherBracketedPaste,
            )
        }
    };

    let still_showing = match transport.get_text(sock, wid, QUESTION_SCREEN_LINES).await {
        Ok(screen) => screen_shows_question(&screen, question),
        Err(_) => true,
    };

    if !still_showing {
        return Ok(AnswerQuestionResult {
            matched_option: result_matched,
            used_other,
            used_fallback: false,
            delivery_method: initial_method,
        });
    }

    // Screen-mismatch fallback: dismiss overlay with Escape and send as normal Dispatch.
    transport.send_key(sock, wid, &["Escape"]).await?;
    let fallback_text = format_fallback_answer(question, result_matched.as_ref(), trimmed);
    match cli {
        WorkerCli::Agy => {
            dispatch_agy(transport, target, &fallback_text, DispatchMode::Queue).await?;
        }
        WorkerCli::Omp => {
            dispatch_omp(transport, target, &fallback_text, DispatchMode::Queue).await?;
        }
    }

    Ok(AnswerQuestionResult {
        matched_option: result_matched,
        used_other,
        used_fallback: true,
        delivery_method: AnswerDeliveryMethod::EscapeDispatchFallback,
    })
}

/// Answers an `agy` `ask_question` prompt over Kitty with `Escape` + `dispatch_agy` fallback.
pub async fn answer_agy_question(
    transport: &dyn TerminalTransport,
    target: WorkerTarget<'_>,
    question: &PendingQuestion,
    answer: &str,
) -> Result<AnswerQuestionResult, TransportError> {
    answer_worker_question_with_cli(transport, WorkerCli::Agy, target, question, answer).await
}

/// Answers an `omp` `ask` prompt over Kitty with `Escape` + `dispatch_omp` fallback.
pub async fn answer_omp_question(
    transport: &dyn TerminalTransport,
    target: WorkerTarget<'_>,
    question: &PendingQuestion,
    answer: &str,
) -> Result<AnswerQuestionResult, TransportError> {
    answer_worker_question_with_cli(transport, WorkerCli::Omp, target, question, answer).await
}
