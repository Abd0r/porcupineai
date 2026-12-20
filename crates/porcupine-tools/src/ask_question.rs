//! `ask_question`: let the agent ask the user a structured question.
//!
//! The tool delegates to a host-provided [`AskQuestionCallback`]:
//!
//! * **Interactive hosts** (TUI / RPC) install a callback with
//!   [`AskQuestionTool::with_callback`] that renders the question + options and
//!   returns the user's answer.
//! * **Headless hosts** use [`AskQuestionTool::new`] (no callback). The tool
//!   then returns a clean, non-error [`ToolOutput`] explaining that the
//!   question could not be shown and instructing the agent to proceed with its
//!   best assumption — it never fails a turn just because nobody can answer.
//!
//! A cancelled question (`Ok(None)`) is also a clean, non-error output.

use crate::util::{object_schema, opt_bool, req_str};
use async_trait::async_trait;
use porcupine_core::{
    AskQuestionCallback, AskQuestionRequest, Result, ToolContext, ToolDefinition, ToolOutput,
    ToolRisk, ToolTrait,
};
use std::sync::Arc;

/// Output returned when nobody can answer (headless / no callback attached).
pub const HEADLESS_MESSAGE: &str = "ask_question: no interactive user is attached in this mode, \
so the question could not be shown.\nDo not wait for an answer: state the assumption you are \
making and continue with your best assumption, choosing the most reasonable option.";
/// Output returned when the user dismissed the question.
pub const CANCELLED_MESSAGE: &str =
    "ask_question: the user cancelled the question (no answer given). Continue with your best \
assumption and say which one you picked.";

/// The `ask_question` tool.
#[derive(Clone, Default)]
pub struct AskQuestionTool {
    callback: Option<Arc<dyn AskQuestionCallback>>,
}

impl std::fmt::Debug for AskQuestionTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AskQuestionTool")
            .field("interactive", &self.callback.is_some())
            .finish()
    }
}

impl AskQuestionTool {
    /// Headless tool: no callback, questions are answered with an explanatory
    /// non-error output.
    pub fn new() -> Self {
        Self { callback: None }
    }

    /// Tool wired to an interactive callback (TUI prompt, RPC, mock in tests).
    pub fn with_callback(callback: Arc<dyn AskQuestionCallback>) -> Self {
        Self {
            callback: Some(callback),
        }
    }

    /// Attach (or replace) the callback on an existing tool.
    pub fn callback(mut self, callback: Arc<dyn AskQuestionCallback>) -> Self {
        self.callback = Some(callback);
        self
    }

    /// True when an interactive callback is attached.
    pub fn is_interactive(&self) -> bool {
        self.callback.is_some()
    }
}

/// Build the [`AskQuestionRequest`] from tool arguments, validating shapes.
pub fn request_from_args(args: &serde_json::Value) -> Result<AskQuestionRequest> {
    let question = req_str(args, "ask_question", "question")?;
    if question.trim().is_empty() {
        return Err(porcupine_core::PorcupineError::tool_args(
            "ask_question",
            "`question` must not be empty",
        ));
    }
    let mut options: Vec<String> = Vec::new();
    match args.get("options") {
        Some(serde_json::Value::Array(items)) => {
            for item in items {
                let text = match item {
                    serde_json::Value::String(s) => s.clone(),
                    serde_json::Value::Null => continue,
                    other => other.to_string(),
                };
                let text = text.trim().to_string();
                if !text.is_empty() {
                    options.push(text);
                }
            }
        }
        Some(serde_json::Value::String(s)) => {
            // A newline / pipe / semicolon separated string is accepted too.
            for part in s.split(['\n', '|', ';']) {
                let part = part.trim();
                if !part.is_empty() {
                    options.push(part.to_string());
                }
            }
        }
        _ => {}
    }
    let allow_free_text = opt_bool(args, "allow_free_text", true);
    Ok(AskQuestionRequest {
        question: question.trim().to_string(),
        options,
        allow_free_text,
    })
}

/// Render the question as plain text for hosts that just need a prompt body.
pub fn render_question(request: &AskQuestionRequest) -> String {
    let mut out = request.question.trim().to_string();
    for (i, option) in request.options.iter().enumerate() {
        out.push_str(&format!("\n{}. {}", i + 1, option));
    }
    if !request.allow_free_text {
        out.push_str("\n(answer must be one of the options above)");
    }
    out
}

#[async_trait]
impl ToolTrait for AskQuestionTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "ask_question".to_string(),
            description: "Ask the user a structured question when a decision genuinely needs \
their input (ambiguous scope, destructive or expensive choice). Provide `question` and \
optionally numbered `options`; `allow_free_text` (default true) lets them type a custom \
answer. In non-interactive mode the tool returns a note telling you to proceed with your \
best assumption — never block on it."
                .to_string(),
            parameters: object_schema(
                serde_json::json!({
                    "question": { "type": "string", "description": "The question to ask the user" },
                    "options": {
                        "oneOf": [
                            { "type": "array", "items": { "type": "string" } },
                            { "type": "string" }
                        ],
                        "description": "Optional choices shown as a numbered list"
                    },
                    "allow_free_text": {
                        "type": "boolean",
                        "description": "Whether a free-text answer is allowed (default true)"
                    }
                }),
                &["question"],
            ),
            risk: ToolRisk::ReadOnly,
            category: "interaction".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let _ = ctx;
        let request = request_from_args(&args)?;
        let rendered = render_question(&request);
        let meta_base = serde_json::json!({
            "question": request.question,
            "options": request.options,
            "allow_free_text": request.allow_free_text,
        });

        let Some(callback) = &self.callback else {
            let mut meta = meta_base;
            meta["answered"] = serde_json::json!(false);
            meta["interactive"] = serde_json::json!(false);
            return Ok(
                ToolOutput::ok(format!("{HEADLESS_MESSAGE}\n\nQuestion was:\n{rendered}"))
                    .with_metadata(meta),
            );
        };

        match callback.ask(request).await? {
            Some(answer) => {
                let mut meta = meta_base;
                meta["answered"] = serde_json::json!(true);
                meta["interactive"] = serde_json::json!(true);
                meta["answer"] = serde_json::json!(answer);
                Ok(ToolOutput::ok(answer).with_metadata(meta))
            }
            None => {
                let mut meta = meta_base;
                meta["answered"] = serde_json::json!(false);
                meta["interactive"] = serde_json::json!(true);
                meta["cancelled"] = serde_json::json!(true);
                Ok(ToolOutput::ok(CANCELLED_MESSAGE).with_metadata(meta))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::test_cwd;
    use porcupine_core::PorcupineError;
    use std::sync::Mutex;
    use tokio::sync::oneshot;

    /// Receiver side of a `oneshot::channel` carrying the user's answer.
    type AnswerRx = oneshot::Receiver<std::result::Result<Option<String>, PorcupineError>>;

    /// Callback backed by a `oneshot::channel`, fulfilled by a spawned task.
    struct ChannelCallback {
        rx: Mutex<Option<AnswerRx>>,
    }

    #[async_trait]
    impl AskQuestionCallback for ChannelCallback {
        async fn ask(
            &self,
            request: AskQuestionRequest,
        ) -> std::result::Result<Option<String>, PorcupineError> {
            let rx = self
                .rx
                .lock()
                .unwrap()
                .take()
                .expect("callback invoked more than once");
            // The answer is produced elsewhere; surface the question for assertions.
            let _ = request.question.len();
            rx.await.unwrap_or(Ok(None))
        }
    }

    /// Callback that records the request it received.
    struct RecordingCallback {
        seen: Mutex<Option<AskQuestionRequest>>,
        answer: Option<String>,
    }

    #[async_trait]
    impl AskQuestionCallback for RecordingCallback {
        async fn ask(
            &self,
            request: AskQuestionRequest,
        ) -> std::result::Result<Option<String>, PorcupineError> {
            *self.seen.lock().unwrap() = Some(request);
            Ok(self.answer.clone())
        }
    }

    struct FailingCallback;
    #[async_trait]
    impl AskQuestionCallback for FailingCallback {
        async fn ask(
            &self,
            _request: AskQuestionRequest,
        ) -> std::result::Result<Option<String>, PorcupineError> {
            Err(PorcupineError::tool("ask_question", "ui channel closed"))
        }
    }

    fn ctx() -> ToolContext {
        test_cwd(&std::env::temp_dir())
    }

    #[tokio::test]
    async fn headless_returns_clean_output_not_an_error() {
        let tool = AskQuestionTool::new();
        assert!(!tool.is_interactive());
        let out = tool
            .execute(
                serde_json::json!({
                    "question": "Which database should I use?",
                    "options": ["postgres", "sqlite"]
                }),
                &ctx(),
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.contains("no interactive user is attached"),
            "{}",
            out.content
        );
        assert!(out.content.contains("best assumption"), "{}", out.content);
        assert!(out.content.contains("1. postgres"), "{}", out.content);
        assert!(out.content.contains("2. sqlite"), "{}", out.content);
        let meta = out.metadata.unwrap();
        assert_eq!(meta["interactive"], false);
        assert_eq!(meta["answered"], false);
    }

    #[tokio::test]
    async fn callback_answer_is_returned_verbatim_via_oneshot() {
        let (tx, rx) = oneshot::channel();
        let tool = AskQuestionTool::with_callback(Arc::new(ChannelCallback {
            rx: Mutex::new(Some(rx)),
        }));
        assert!(tool.is_interactive());

        // The answer arrives from another task while `ask` is waiting.
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            let _ = tx.send(Ok(Some("postgres".to_string())));
        });

        let out = tool
            .execute(
                serde_json::json!({
                    "question": "Which database?",
                    "options": ["postgres", "sqlite"],
                    "allow_free_text": false
                }),
                &ctx(),
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.content, "postgres");
        let meta = out.metadata.unwrap();
        assert_eq!(meta["answered"], true);
        assert_eq!(meta["allow_free_text"], false);
        assert_eq!(meta["answer"], "postgres");
    }

    #[tokio::test]
    async fn cancelled_question_is_a_clean_output() {
        let (tx, rx) = oneshot::channel();
        let tool = AskQuestionTool::with_callback(Arc::new(ChannelCallback {
            rx: Mutex::new(Some(rx)),
        }));
        tokio::spawn(async move {
            let _ = tx.send(Ok(None));
        });
        let out = tool
            .execute(serde_json::json!({"question": "Proceed?"}), &ctx())
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("cancelled"), "{}", out.content);
        let meta = out.metadata.unwrap();
        assert_eq!(meta["cancelled"], true);
        assert_eq!(meta["answered"], false);
    }

    #[tokio::test]
    async fn callback_error_propagates_as_porcupine_error() {
        let tool = AskQuestionTool::new().callback(Arc::new(FailingCallback));
        let err = tool
            .execute(serde_json::json!({"question": "anyone?"}), &ctx())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("ui channel closed"), "{err}");
    }

    #[tokio::test]
    async fn request_is_parsed_into_options_and_free_text_flag() {
        let recorder = Arc::new(RecordingCallback {
            seen: Mutex::new(None),
            answer: Some("sqlite".to_string()),
        });
        let tool = AskQuestionTool::with_callback(recorder.clone());
        let out = tool
            .execute(
                serde_json::json!({
                    "question": "  Pick one  ",
                    "options": ["postgres", " sqlite ", ""],
                }),
                &ctx(),
            )
            .await
            .unwrap();
        assert_eq!(out.content, "sqlite");
        let seen = recorder.seen.lock().unwrap().clone().unwrap();
        assert_eq!(seen.question, "Pick one");
        assert_eq!(seen.options, vec!["postgres", "sqlite"]);
        assert!(seen.allow_free_text);
    }

    #[tokio::test]
    async fn string_options_are_split_and_flag_honoured() {
        let recorder = Arc::new(RecordingCallback {
            seen: Mutex::new(None),
            answer: None,
        });
        let tool = AskQuestionTool::with_callback(recorder.clone());
        let _ = tool
            .execute(
                serde_json::json!({
                    "question": "Which?",
                    "options": "a | b ; c",
                    "allow_free_text": false
                }),
                &ctx(),
            )
            .await
            .unwrap();
        let seen = recorder.seen.lock().unwrap().clone().unwrap();
        assert_eq!(seen.options, vec!["a", "b", "c"]);
        assert!(!seen.allow_free_text);
    }

    #[tokio::test]
    async fn missing_or_empty_question_is_an_argument_error() {
        let tool = AskQuestionTool::new();
        let err = tool
            .execute(serde_json::json!({}), &ctx())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("question"), "{err}");
        let err = tool
            .execute(serde_json::json!({"question": "   "}), &ctx())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("must not be empty"), "{err}");
    }

    #[test]
    fn render_question_numbers_options_and_marks_free_text_off() {
        let req = AskQuestionRequest {
            question: "Pick a target".to_string(),
            options: vec!["debug".to_string(), "release".to_string()],
            allow_free_text: false,
        };
        let rendered = render_question(&req);
        assert!(rendered.starts_with("Pick a target"));
        assert!(rendered.contains("1. debug"));
        assert!(rendered.contains("2. release"));
        assert!(rendered.contains("must be one of the options"));
    }

    #[test]
    fn definition_shape_is_registrable() {
        let def = AskQuestionTool::new().definition();
        assert_eq!(def.name, "ask_question");
        assert_eq!(def.risk, ToolRisk::ReadOnly);
        assert!(def.risk.is_read_only());
        assert_eq!(def.parameters["required"], serde_json::json!(["question"]));
    }
}
