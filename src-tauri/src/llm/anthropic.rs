use crate::{
    error::Error,
    llm::{prompts, verifier, ModelTier, ProcessRequest, ProcessedText, TextProcessor},
    network::guard::NetworkGuard,
};
use async_trait::async_trait;
use reqwest::{header::HeaderValue, StatusCode};
use std::time::{Duration, Instant};

const MESSAGES_URL: &str = "https://api.anthropic.com/v1/messages";
const FAST_MODEL: &str = "claude-haiku-4-5";
const QUALITY_MODEL: &str = "claude-sonnet-4-6";

/// One Messages API round trip; the only part of this module that opens a socket.
#[async_trait]
trait Transport: Send + Sync {
    /// Returns the HTTP status and, for a successful status, the response body.
    async fn post(&self, body: Vec<u8>) -> Result<(StatusCode, Vec<u8>), Error>;
}

struct HttpsTransport {
    api_key: HeaderValue,
    network: NetworkGuard,
}

/// The key as a sensitive header value. A key that cannot be sent is reported
/// as a key problem here, not later as a request that timed out.
fn api_key_header(api_key: &str) -> Result<HeaderValue, Error> {
    let api_key = api_key.trim();
    match HeaderValue::from_str(api_key) {
        Ok(mut header) if !api_key.is_empty() => {
            header.set_sensitive(true);
            Ok(header)
        }
        _ => Err(Error::LlmAuth(
            "Anthropic API key is empty or malformed".into(),
        )),
    }
}

#[async_trait]
impl Transport for HttpsTransport {
    async fn post(&self, body: Vec<u8>) -> Result<(StatusCode, Vec<u8>), Error> {
        let response = self
            .network
            .request_method(MESSAGES_URL, reqwest::Method::POST)
            .map_err(|e| Error::LlmTimeout(e.to_string()))?
            .header("x-api-key", self.api_key.clone())
            .header("anthropic-version", "2023-06-01")
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .map_err(|e| Error::LlmTimeout(e.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Ok((status, Vec::new()));
        }
        let body = response
            .bytes()
            .await
            .map_err(|e| Error::LlmTimeout(e.to_string()))?;
        Ok((status, body.to_vec()))
    }
}

/// Explicit, dormant-until-called Anthropic boundary. Construction creates no
/// socket; `process` is the sole method that can submit a request.
pub struct AnthropicProcessor {
    transport: Box<dyn Transport>,
    timeout: Duration,
}
impl AnthropicProcessor {
    pub fn new(api_key: impl Into<String>, timeout: Duration) -> Result<Self, Error> {
        Ok(Self {
            transport: Box::new(HttpsTransport {
                api_key: api_key_header(&api_key.into())?,
                network: NetworkGuard::for_api().map_err(|e| Error::LlmTimeout(e.to_string()))?,
            }),
            timeout,
        })
    }
}

#[async_trait]
impl TextProcessor for AnthropicProcessor {
    async fn process(&self, req: ProcessRequest) -> Result<ProcessedText, Error> {
        let prompt = prompts::assemble(&req);
        let cap = max_output_tokens(req.model_tier);
        let budget = max_tokens(req.raw_text.len()).min(cap);
        let deadline = RetryDeadline::new(self.timeout);
        let (mut text, mut truncated) = self
            .call(&prompt, req.model_tier, budget, &deadline)
            .await?;
        // A budget that is already at the model's cap cannot be raised.
        if truncated && budget < cap {
            let doubled = budget.saturating_mul(2).min(cap);
            (text, truncated) = self
                .call(&prompt, req.model_tier, doubled, &deadline)
                .await?;
        }
        if truncated {
            // The tail of the dictation is missing; the raw transcript is safer.
            return Err(Error::LlmVerify("LLM output was truncated".into()));
        }
        verifier::verify_request(&req, &text)?;
        let text = fill_journal_date(&req.rewrite, text)?;
        Ok(ProcessedText { text })
    }
}

impl AnthropicProcessor {
    async fn call(
        &self,
        prompt: &prompts::AssembledPrompt,
        tier: ModelTier,
        budget: u32,
        deadline: &RetryDeadline,
    ) -> Result<(String, bool), Error> {
        let body = request_body(prompt, tier, budget).to_string().into_bytes();
        let mut retried = false;
        let (status, response) = loop {
            let reply =
                tokio::time::timeout(deadline.remaining()?, self.transport.post(body.clone()))
                    .await
                    .map_err(|_| {
                        Error::LlmTimeout("Anthropic request exceeded postprocess.timeoutMs".into())
                    })??;
            let transient = reply.0 == StatusCode::TOO_MANY_REQUESTS || reply.0.is_server_error();
            if retried || !transient {
                break reply;
            }
            retried = true;
            tokio::time::sleep(deadline.retry_backoff()?).await;
        };
        // 401: unknown or revoked key. 403: a key that may not make this call.
        // Neither is fixed by waiting, so both send the user to the key.
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(Error::LlmAuth(format!(
                "Anthropic API key was rejected (HTTP {status})"
            )));
        }
        if !status.is_success() {
            return Err(Error::LlmTimeout(format!(
                "Anthropic returned HTTP {status}"
            )));
        }
        let value: serde_json::Value =
            serde_json::from_slice(&response).map_err(|e| Error::LlmTimeout(e.to_string()))?;
        let maxed =
            value.get("stop_reason").and_then(serde_json::Value::as_str) == Some("max_tokens");
        Ok((extract_text(&value)?, maxed))
    }
}

/// The journal template asks for a literal `{{today}}` date line, which the
/// model cannot know. SQLite supplies the local date without a date crate.
fn fill_journal_date(rewrite: &prompts::RewriteBlock, text: String) -> Result<String, Error> {
    let journal = prompts::RewriteBlock::Template(prompts::TemplateId::Journal);
    if *rewrite != journal {
        return Ok(text);
    }
    let today: String = rusqlite::Connection::open_in_memory()
        .and_then(|db| db.query_row("SELECT date('now', 'localtime')", [], |row| row.get(0)))
        .map_err(|e| Error::DbIo(e.to_string()))?;
    Ok(text.replace("{{today}}", &today))
}

/// A monotonic deadline shared by every attempt for one `process` call.
struct RetryDeadline {
    ends_at: Instant,
}

impl RetryDeadline {
    const RETRY_BACKOFF: Duration = Duration::from_millis(500);

    fn new(timeout: Duration) -> Self {
        Self {
            ends_at: Instant::now() + timeout,
        }
    }

    fn remaining(&self) -> Result<Duration, Error> {
        self.ends_at
            .checked_duration_since(Instant::now())
            .ok_or_else(|| {
                Error::LlmTimeout("Anthropic request exceeded postprocess.timeoutMs".into())
            })
    }

    fn retry_backoff(&self) -> Result<Duration, Error> {
        Self::retry_backoff_for(self.remaining()?)
    }

    fn retry_backoff_for(remaining: Duration) -> Result<Duration, Error> {
        if remaining < Self::RETRY_BACKOFF {
            Err(Error::LlmTimeout(
                "Anthropic retry would exceed postprocess.timeoutMs".into(),
            ))
        } else {
            Ok(Self::RETRY_BACKOFF)
        }
    }
}

/// Output budget asked for a transcript of `bytes` UTF-8 bytes. Bytes rather
/// than characters: a character of a non-Latin script costs far more tokens
/// than an ASCII one, and the budget is only a ceiling.
pub fn max_tokens(bytes: usize) -> u32 {
    let estimate = u32::try_from(bytes / 3).unwrap_or(u32::MAX);
    1024_u32.max(estimate.saturating_mul(2))
}

/// The largest `max_tokens` the tier's model accepts; more is an HTTP 400.
fn max_output_tokens(tier: ModelTier) -> u32 {
    match tier {
        ModelTier::Fast => 64_000,
        ModelTier::Quality => 128_000,
    }
}

fn request_body(
    prompt: &prompts::AssembledPrompt,
    tier: ModelTier,
    budget: u32,
) -> serde_json::Value {
    serde_json::json!({"model": match tier { ModelTier::Fast => FAST_MODEL, ModelTier::Quality => QUALITY_MODEL }, "max_tokens": budget, "temperature": match tier { ModelTier::Fast => 0.2, ModelTier::Quality => 0.4 }, "system": prompt.system, "messages": [{"role":"user", "content":prompt.user}]})
}
fn extract_text(value: &serde_json::Value) -> Result<String, Error> {
    let text = value
        .get("content")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter(|block| block.get("type").and_then(serde_json::Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(serde_json::Value::as_str))
        .collect::<String>();
    if text.is_empty() {
        Err(Error::LlmVerify(
            "Anthropic response contained no text blocks".into(),
        ))
    } else {
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::prompts::{AssembledPrompt, LanguageRule, RewriteBlock, StyleId, TemplateId};
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
    };

    /// Stands in for the network socket: answers from a script, records bodies.
    struct Scripted {
        replies: Mutex<VecDeque<(StatusCode, serde_json::Value)>>,
        sent: Sent,
    }

    type Sent = Arc<Mutex<Vec<serde_json::Value>>>;

    #[async_trait]
    impl Transport for Scripted {
        async fn post(&self, body: Vec<u8>) -> Result<(StatusCode, Vec<u8>), Error> {
            self.sent
                .lock()
                .unwrap()
                .push(serde_json::from_slice(&body).unwrap());
            let (status, reply) = self.replies.lock().unwrap().pop_front().unwrap();
            Ok((status, reply.to_string().into_bytes()))
        }
    }

    fn scripted(replies: Vec<(StatusCode, serde_json::Value)>) -> (AnthropicProcessor, Sent) {
        let sent = Sent::default();
        let processor = AnthropicProcessor {
            transport: Box::new(Scripted {
                replies: Mutex::new(replies.into()),
                sent: sent.clone(),
            }),
            timeout: Duration::from_secs(30),
        };
        (processor, sent)
    }

    fn reply(stop_reason: &str, text: &str) -> (StatusCode, serde_json::Value) {
        let body = serde_json::json!({
            "stop_reason": stop_reason,
            "content": [{"type": "text", "text": text}],
        });
        (StatusCode::OK, body)
    }

    fn request(raw_text: &str) -> ProcessRequest {
        ProcessRequest {
            raw_text: raw_text.into(),
            glossary: vec![],
            style: StyleId::Default,
            rewrite: RewriteBlock::Clean,
            language_rule: LanguageRule::KeepSpeaker,
            app_name: "Notes".into(),
            model_tier: ModelTier::Fast,
        }
    }

    fn budgets(sent: &Sent) -> Vec<u64> {
        sent.lock()
            .unwrap()
            .iter()
            .filter_map(|body| body["max_tokens"].as_u64())
            .collect()
    }

    #[tokio::test]
    async fn fr_7_4_a_document_built_from_a_short_dictation_is_returned() {
        let draft = format!(
            "Why remote work sticks\n\n{}",
            "It saves a commute. ".repeat(60)
        );
        let (processor, _) = scripted(vec![reply("end_turn", &draft)]);
        let mut req = request("write up why remote work sticks");
        req.rewrite = RewriteBlock::Template(TemplateId::BlogDraft);
        let result = processor.process(req).await;
        assert_eq!(
            result.map(|done| done.text).map_err(|e| e.code()),
            Ok(draft)
        );
    }

    #[tokio::test]
    async fn section_7_5_the_journal_date_line_carries_the_date() {
        let (processor, _) = scripted(vec![reply("end_turn", "{{today}}\nWent for a run.")]);
        let mut req = request("went for a run this morning");
        req.rewrite = RewriteBlock::Template(TemplateId::Journal);
        let text = processor.process(req).await.unwrap().text;
        let dated = regex::Regex::new(r"^\d{4}-\d{2}-\d{2}\nWent for a run\.$").unwrap();
        assert!(dated.is_match(&text), "{text:?}");
    }

    #[tokio::test]
    async fn section_7_5_dictated_braces_survive_outside_the_journal_template() {
        let (processor, _) = scripted(vec![reply("end_turn", "Keep {{today}} in the header.")]);
        let result = processor.process(request("keep today in the header")).await;
        assert_eq!(result.unwrap().text, "Keep {{today}} in the header.");
    }

    #[tokio::test]
    async fn section_10_1_a_truncated_reply_is_retried_once_with_double_the_budget() {
        let (processor, sent) = scripted(vec![
            reply("max_tokens", "Send the"),
            reply("end_turn", "Send the whole report."),
        ]);
        let result = processor.process(request("send the whole report")).await;
        assert_eq!(result.unwrap().text, "Send the whole report.");
        assert_eq!(budgets(&sent), [1024, 2048]);
    }

    #[tokio::test]
    async fn section_10_1_output_still_truncated_after_the_retry_is_rejected() {
        let (processor, sent) = scripted(vec![
            reply("max_tokens", "Send the"),
            reply("max_tokens", "Send the whole"),
        ]);
        let result = processor.process(request("send the whole report")).await;
        assert_eq!(
            result.map(|done| done.text).map_err(|error| error.code()),
            Err("LLM-VERIFY"),
            "cut-off text must never be injected"
        );
        assert_eq!(budgets(&sent), [1024, 2048]);
    }

    #[tokio::test]
    async fn section_10_1_the_retry_budget_stops_at_the_model_cap() {
        let (processor, sent) =
            scripted(vec![reply("max_tokens", "cut"), reply("end_turn", "Done.")]);
        // 60 kB asks for 40,000 tokens; doubling that is more than the model has.
        let result = processor.process(request(&"word ".repeat(12_000))).await;
        assert_eq!(result.unwrap().text, "Done.");
        assert_eq!(budgets(&sent), [40_000, 64_000]);
    }

    #[tokio::test]
    async fn section_10_1_a_truncated_reply_at_the_model_cap_is_not_retried() {
        // 240 kB asks for more than either model can return.
        let long = "word ".repeat(48_000);
        for (tier, cap) in [(ModelTier::Fast, 64_000), (ModelTier::Quality, 128_000)] {
            let (processor, sent) =
                scripted(vec![reply("max_tokens", "cut"), reply("max_tokens", "cut")]);
            let mut req = request(&long);
            req.model_tier = tier;
            let result = processor.process(req).await;
            assert_eq!(
                result.map(|done| done.text).map_err(|error| error.code()),
                Err("LLM-VERIFY")
            );
            assert_eq!(budgets(&sent), [cap]);
        }
    }

    #[test]
    fn section_10_1_an_absurd_input_length_does_not_wrap_the_budget() {
        assert_eq!(max_tokens(usize::MAX), u32::MAX);
    }

    #[tokio::test]
    async fn section_14_a_forbidden_key_is_reported_as_a_key_problem() {
        let refusal = serde_json::json!({"type":"error","error":{"type":"permission_error"}});
        let (processor, sent) = scripted(vec![(StatusCode::FORBIDDEN, refusal)]);
        let result = processor.process(request("send the report")).await;
        assert_eq!(
            result.map(|done| done.text).map_err(|error| error.code()),
            Err("LLM-AUTH")
        );
        assert_eq!(budgets(&sent).len(), 1, "a refused key must not be retried");
    }

    #[test]
    fn section_14_a_key_that_cannot_be_sent_is_a_key_problem_not_a_timeout() {
        for key in ["sk-ant-a\nb", "sk-ant-a\u{7f}", "", " \r\n"] {
            let error = AnthropicProcessor::new(key, Duration::from_secs(1)).err();
            assert_eq!(error.map(|e| e.code()), Some("LLM-AUTH"), "{key:?}");
        }
    }

    #[test]
    fn p_3_the_key_header_is_trimmed_and_marked_sensitive() {
        let header = api_key_header(" sk-ant-test\r\n").unwrap();
        assert_eq!(header, "sk-ant-test");
        assert!(header.is_sensitive());
    }

    #[test]
    fn section_10_1_request_uses_pinned_messages_shape_and_fast_parameters() {
        let body = request_body(
            &AssembledPrompt {
                system: "system".into(),
                user: "user".into(),
            },
            ModelTier::Fast,
            max_tokens(1),
        );
        assert_eq!(body["model"], "claude-haiku-4-5");
        assert_eq!(body["temperature"], 0.2);
        assert_eq!(body["max_tokens"], 1024);
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"], "user");
    }

    #[test]
    fn section_10_1_quality_uses_quality_model_and_transform_temperature() {
        let body = request_body(
            &AssembledPrompt {
                system: "system".into(),
                user: "user".into(),
            },
            ModelTier::Quality,
            max_tokens(2_100),
        );
        assert_eq!(body["model"], "claude-sonnet-4-6");
        assert_eq!(body["temperature"], 0.4);
        assert_eq!(body["max_tokens"], 1400);
    }

    #[test]
    fn section_10_1_concatenates_all_text_response_blocks() {
        let response = serde_json::json!({"content":[{"type":"thinking","thinking":"..."},{"type":"text","text":"Hello"},{"type":"text","text":" world"}]});
        assert_eq!(extract_text(&response).unwrap(), "Hello world");
    }

    #[test]
    fn section_10_1_retry_is_not_started_when_its_500ms_backoff_exceeds_overall_deadline() {
        assert!(RetryDeadline::retry_backoff_for(Duration::from_millis(499)).is_err());
    }

    #[test]
    fn section_10_1_retry_uses_the_single_remaining_overall_budget() {
        assert_eq!(
            RetryDeadline::retry_backoff_for(Duration::from_millis(500)).unwrap(),
            Duration::from_millis(500)
        );
    }
}
