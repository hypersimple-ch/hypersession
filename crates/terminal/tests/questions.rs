use std::collections::VecDeque;
use std::path::Path;
use std::sync::Mutex;

use hypersession_core::{PendingQuestion, QuestionOption};
use hypersession_terminal::{
    AnswerDeliveryMethod, KittyWindowInfo, OmpIpcRequest, OmpIpcResponse, TerminalTransport,
    TransportError, WorkerTarget, answer_agy_question, answer_omp_question, match_question_option,
};

#[derive(Default)]
struct RecordingTransport {
    sent_texts: Mutex<Vec<(String, u64, String, bool)>>,
    sent_keys: Mutex<Vec<(String, u64, Vec<String>)>>,
    ipc_calls: Mutex<Vec<(u32, OmpIpcRequest)>>,
    fail_ipc: bool,
    screen_texts: Mutex<VecDeque<String>>,
}

impl RecordingTransport {
    fn new(fail_ipc: bool, screens: &[&str]) -> Self {
        Self {
            fail_ipc,
            screen_texts: Mutex::new(screens.iter().map(|s| (*s).to_string()).collect()),
            ..Default::default()
        }
    }
}

#[async_trait::async_trait]
impl TerminalTransport for RecordingTransport {
    async fn discover_sockets(&self) -> Result<Vec<String>, TransportError> {
        Ok(Vec::new())
    }

    async fn list_windows(&self, _socket: &str) -> Result<Vec<KittyWindowInfo>, TransportError> {
        Ok(Vec::new())
    }

    async fn focus_window(&self, _socket: &str, _window_id: u64) -> Result<(), TransportError> {
        Ok(())
    }

    async fn close_window(&self, _socket: &str, _window_id: u64) -> Result<(), TransportError> {
        Ok(())
    }

    async fn get_text(
        &self,
        _socket: &str,
        _window_id: u64,
        _lines: usize,
    ) -> Result<String, TransportError> {
        Ok(self
            .screen_texts
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_default())
    }

    async fn send_text(
        &self,
        socket: &str,
        window_id: u64,
        text: &str,
        bracketed_paste: bool,
    ) -> Result<(), TransportError> {
        self.sent_texts.lock().unwrap().push((
            socket.to_string(),
            window_id,
            text.to_string(),
            bracketed_paste,
        ));
        Ok(())
    }

    async fn send_key(
        &self,
        socket: &str,
        window_id: u64,
        keys: &[&str],
    ) -> Result<(), TransportError> {
        self.sent_keys.lock().unwrap().push((
            socket.to_string(),
            window_id,
            keys.iter().map(|k| (*k).to_string()).collect(),
        ));
        Ok(())
    }

    async fn launch_tab(
        &self,
        _socket: &str,
        _cwd: &Path,
        _title: Option<&str>,
        _cmd: &[String],
    ) -> Result<u64, TransportError> {
        Ok(1)
    }

    async fn omp_ipc_request(
        &self,
        pid: u32,
        request: &OmpIpcRequest,
    ) -> Result<OmpIpcResponse, TransportError> {
        self.ipc_calls.lock().unwrap().push((pid, request.clone()));
        if self.fail_ipc {
            return Err(TransportError::OmpIpcUnavailable(pid));
        }
        Ok(OmpIpcResponse {
            ok: true,
            message: Some("ok".to_string()),
            models: None,
            error: None,
        })
    }
}

fn target(pid: u32) -> WorkerTarget<'static> {
    WorkerTarget {
        pid,
        kitty_socket: Some("unix:/tmp/kitty-1"),
        kitty_window_id: Some(7),
    }
}

fn sample_question() -> PendingQuestion {
    PendingQuestion {
        request_id: "req-1".to_string(),
        question: "Which database should we use?".to_string(),
        options: vec![
            QuestionOption {
                id: "sqlite".to_string(),
                label: "SQLite (local)".to_string(),
                description: None,
                selected: false,
            },
            QuestionOption {
                id: "postgres".to_string(),
                label: "PostgreSQL".to_string(),
                description: None,
                selected: false,
            },
            QuestionOption {
                id: "duckdb".to_string(),
                label: "DuckDB analytics".to_string(),
                description: None,
                selected: false,
            },
        ],
        multi_select: false,
        raw_html: None,
        created_at: "2026-12-24T00:00:00Z".to_string(),
    }
}

#[test]
fn matches_numbered_exact_case_insensitive_and_unambiguous_substring() {
    let q = sample_question();

    // 1-based numeric index forms
    assert_eq!(match_question_option(&q, "1").unwrap().index, 1);
    assert_eq!(match_question_option(&q, "option 2").unwrap().index, 2);
    assert_eq!(match_question_option(&q, "3").unwrap().index, 3);
    assert!(match_question_option(&q, "0").is_none());
    assert!(match_question_option(&q, "4").is_none());

    // Exact label and id
    assert_eq!(match_question_option(&q, "PostgreSQL").unwrap().index, 2);
    assert_eq!(match_question_option(&q, "sqlite").unwrap().index, 1);

    // Case-insensitive label and id
    assert_eq!(match_question_option(&q, "postgresql").unwrap().index, 2);
    assert_eq!(match_question_option(&q, "DUCKDB").unwrap().index, 3);

    // Unambiguous substring
    assert_eq!(match_question_option(&q, "analytics").unwrap().index, 3);
    assert_eq!(match_question_option(&q, "local").unwrap().index, 1);

    // Ambiguous substring ("db" appears in duckdb) vs truly ambiguous ("l" appears in multiple)
    assert!(match_question_option(&q, "l").is_none());

    // Unmatched free text
    assert!(match_question_option(&q, "Use Redis instead").is_none());
}

#[tokio::test]
async fn answers_matched_option_on_agy_and_omp_and_checks_dismissal() {
    let q = sample_question();

    // agy: selects option 2 ("PostgreSQL") via Down + Enter and verifies screen dismissed.
    let agy_transport = RecordingTransport::new(false, &["Running migration with PostgreSQL..."]);
    let res = answer_agy_question(&agy_transport, target(101), &q, "postgres")
        .await
        .expect("answer_agy_question should succeed");
    assert_eq!(res.matched_option.as_ref().unwrap().index, 2);
    assert!(!res.used_other);
    assert!(!res.used_fallback);
    assert_eq!(res.delivery_method, AnswerDeliveryMethod::OptionKeypress);
    {
        let agy_keys = agy_transport.sent_keys.lock().unwrap();
        assert_eq!(agy_keys[0].2, vec!["Down"]);
        assert_eq!(agy_keys[1].2, vec!["Enter"]);
        assert!(agy_transport.sent_texts.lock().unwrap().is_empty());
    }

    // omp: selects option 3 ("DuckDB analytics") via substring match and verifies screen dismissed.
    let omp_transport = RecordingTransport::new(false, &["Continuing analysis..."]);
    let res = answer_omp_question(&omp_transport, target(202), &q, "analytics")
        .await
        .expect("answer_omp_question should succeed");
    assert_eq!(res.matched_option.as_ref().unwrap().index, 3);
    assert!(!res.used_other);
    assert!(!res.used_fallback);
    assert_eq!(res.delivery_method, AnswerDeliveryMethod::OptionKeypress);
    let omp_keys = omp_transport.sent_keys.lock().unwrap();
    assert_eq!(omp_keys[0].2, vec!["Down"]);
    assert_eq!(omp_keys[1].2, vec!["Down"]);
    assert_eq!(omp_keys[2].2, vec!["Enter"]);
    assert!(omp_transport.sent_texts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn answers_free_text_via_other_option_with_bracketed_paste() {
    // Explicit "Other" option present at index 3.
    let mut q = sample_question();
    q.options.push(QuestionOption {
        id: "other".to_string(),
        label: "Other".to_string(),
        description: None,
        selected: false,
    });

    let transport = RecordingTransport::new(false, &["Okay, using Redis instead."]);
    let res = answer_agy_question(&transport, target(101), &q, "Use Redis instead")
        .await
        .expect("answer via other should succeed");
    assert_eq!(res.matched_option.as_ref().unwrap().index, 4);
    assert!(res.used_other);
    assert!(!res.used_fallback);
    assert_eq!(
        res.delivery_method,
        AnswerDeliveryMethod::OtherBracketedPaste
    );

    {
        let keys = transport.sent_keys.lock().unwrap();
        assert_eq!(keys.len(), 5); // 3x Down, Enter (activate Other), Enter (submit free text)
        assert_eq!(keys[0].2, vec!["Down"]);
        assert_eq!(keys[1].2, vec!["Down"]);
        assert_eq!(keys[2].2, vec!["Down"]);
        assert_eq!(keys[3].2, vec!["Enter"]);
        assert_eq!(keys[4].2, vec!["Enter"]);
        let texts = transport.sent_texts.lock().unwrap();
        assert_eq!(
            *texts,
            vec![(
                "unix:/tmp/kitty-1".to_string(),
                7,
                "Use Redis instead".to_string(),
                true
            )]
        );
    }

    // Without explicit "Other" option, uses implicit trailing "Other" slot (len + 1 = 4).
    let q_no_other = sample_question();
    let omp_transport = RecordingTransport::new(false, &["Got it, using Redis."]);
    let res = answer_omp_question(&omp_transport, target(202), &q_no_other, "Use Redis instead")
        .await
        .expect("answer via trailing other should succeed");
    assert!(res.matched_option.is_none());
    assert!(res.used_other);
    assert!(!res.used_fallback);
    assert_eq!(
        res.delivery_method,
        AnswerDeliveryMethod::OtherBracketedPaste
    );
    let omp_keys = omp_transport.sent_keys.lock().unwrap();
    assert_eq!(omp_keys[0].2, vec!["Down"]);
    assert_eq!(omp_keys[1].2, vec!["Down"]);
    assert_eq!(omp_keys[2].2, vec!["Down"]);
    assert_eq!(omp_keys[3].2, vec!["Enter"]);
    assert_eq!(omp_keys[4].2, vec!["Enter"]);
    let omp_texts = omp_transport.sent_texts.lock().unwrap();
    assert_eq!(omp_texts[0].2, "Use Redis instead");
    assert!(omp_texts[0].3);
}

#[tokio::test]
async fn falls_back_to_escape_and_dispatch_when_question_remains_on_screen() {
    let q = sample_question();

    // agy fallback: screen still shows the question overlay after keypress submission.
    let agy_transport = RecordingTransport::new(
        false,
        &["Which database should we use?\n> 1. SQLite (local)\n  2. PostgreSQL"],
    );
    let res = answer_agy_question(&agy_transport, target(101), &q, "2")
        .await
        .expect("agy fallback should succeed");
    assert!(res.used_fallback);
    assert_eq!(
        res.delivery_method,
        AnswerDeliveryMethod::EscapeDispatchFallback
    );
    {
        let keys = agy_transport.sent_keys.lock().unwrap();
        assert!(keys.iter().any(|k| k.2 == vec!["Escape"]));
        assert_eq!(keys.last().unwrap().2, vec!["Enter"]);
        let texts = agy_transport.sent_texts.lock().unwrap();
        assert_eq!(texts.len(), 1);
        assert!(texts[0].3);
        assert!(texts[0].2.contains("PostgreSQL"));
    }

    // omp fallback: Escape over Kitty, then normal dispatch_omp (IPC when available).
    let omp_transport = RecordingTransport::new(
        false,
        &["Which database should we use?\n> 1. SQLite (local)\n  2. PostgreSQL"],
    );
    let res = answer_omp_question(&omp_transport, target(202), &q, "Use Redis")
        .await
        .expect("omp fallback should succeed");
    assert!(res.used_fallback);
    assert_eq!(
        res.delivery_method,
        AnswerDeliveryMethod::EscapeDispatchFallback
    );
    let omp_keys = omp_transport.sent_keys.lock().unwrap();
    assert!(omp_keys.iter().any(|k| k.2 == vec!["Escape"]));
    let ipc_calls = omp_transport.ipc_calls.lock().unwrap();
    assert_eq!(ipc_calls.len(), 1);
    match &ipc_calls[0].1 {
        OmpIpcRequest::Dispatch { text, .. } => assert!(text.contains("Use Redis")),
        other => panic!("expected Dispatch IPC call, got {other:?}"),
    }
}
