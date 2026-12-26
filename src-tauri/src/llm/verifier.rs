use crate::{
    error::Error,
    llm::{
        prompts::{LanguageRule, PersonaId, RewriteBlock},
        ProcessRequest,
    },
};

/// §7.4 runaway guard: the longest acceptable result, in characters. The floor
/// keeps very short dictations from being rejected by the ratio alone.
#[derive(Clone, Copy)]
struct Allowance {
    ratio: usize,
    floor: usize,
}

/// Plain cleanup returns a tidied copy of the transcript.
const CLEANUP: Allowance = Allowance {
    ratio: 4,
    floor: 200,
};
/// Persona rewrites and translation reword it, possibly in another script.
const REWORDING: Allowance = Allowance {
    ratio: 8,
    floor: 600,
};
/// Templates and custom prompts build a whole document from a few spoken words.
const DOCUMENT: Allowance = Allowance {
    ratio: 8,
    floor: 8_000,
};

/// Enforces all three §7.4 post-call invariants for a plain cleanup result.
pub fn verify(input: &str, output: &str) -> Result<(), Error> {
    check(input, output, CLEANUP)
}

/// [`verify`] with the length bound that fits what `req` asked the model to do.
pub fn verify_request(req: &ProcessRequest, output: &str) -> Result<(), Error> {
    let allowance = match (&req.rewrite, &req.language_rule) {
        (RewriteBlock::Template(_) | RewriteBlock::Custom(_), _) => DOCUMENT,
        (RewriteBlock::Persona(persona), _) if *persona != PersonaId::Clean => REWORDING,
        (_, LanguageRule::TranslateTo(_)) => REWORDING,
        _ => CLEANUP,
    };
    check(&req.raw_text, output, allowance)
}

fn check(input: &str, output: &str, allowance: Allowance) -> Result<(), Error> {
    let limit = input
        .chars()
        .count()
        .saturating_mul(allowance.ratio)
        .max(allowance.floor);
    if output.trim().is_empty() || output.chars().count() > limit {
        return Err(Error::LlmVerify(
            "LLM output was empty or exceeded the runaway guard".into(),
        ));
    }
    if placeholders(input) != placeholders(output) {
        return Err(Error::LlmVerify(
            "LLM output did not preserve snippet placeholders".into(),
        ));
    }
    Ok(())
}

/// Every snippet token of `text`, sorted, one entry per occurrence. Output must
/// match input exactly: a dropped, repeated or invented token would restore the
/// wrong snippet text.
fn placeholders(text: &str) -> Vec<&str> {
    let mut tokens = placeholder_re()
        .find_iter(text)
        .map(|m| m.as_str())
        .collect::<Vec<_>>();
    tokens.sort_unstable();
    tokens
}

fn placeholder_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"⟦S[^⟧]*⟧").expect("static placeholder regex"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{
        prompts::{LanguageRule, PersonaId, RewriteBlock, StyleId, TemplateId},
        ModelTier,
    };

    fn request(raw_text: &str, rewrite: RewriteBlock, language: LanguageRule) -> ProcessRequest {
        ProcessRequest {
            raw_text: raw_text.into(),
            glossary: vec![],
            style: StyleId::Default,
            rewrite,
            language_rule: language,
            app_name: "Notes".into(),
            model_tier: ModelTier::Fast,
        }
    }

    #[test]
    fn fr_7_4_runaway_guard_counts_characters_not_bytes() {
        let input = "a".repeat(100);
        // 300 characters (900 bytes) is within four times 100 characters.
        assert!(verify(&input, &"あ".repeat(300)).is_ok());
        assert!(verify(&input, &"あ".repeat(401)).is_err());
    }

    #[test]
    fn fr_7_4_short_dictations_are_not_rejected_as_runaway() {
        assert!(verify("thanks", "Thank you so much, I really appreciate it.").is_ok());
        let commit =
            "fix(auth): correct login redirect\n\nThe login handler redirected to a stale URL.";
        assert!(verify("fix login bug", commit).is_ok());
        assert!(verify("thanks", &"x".repeat(200)).is_ok());
        assert!(verify("thanks", &"x".repeat(201)).is_err());
    }

    #[test]
    fn fr_7_4_translation_and_persona_rewrites_get_more_room_than_cleanup() {
        let output = "x".repeat(600);
        for req in [
            request(
                "好的",
                RewriteBlock::Clean,
                LanguageRule::TranslateTo("English".into()),
            ),
            request(
                "ok",
                RewriteBlock::Persona(PersonaId::Social),
                LanguageRule::KeepSpeaker,
            ),
        ] {
            assert!(verify_request(&req, &output).is_ok(), "{req:?}");
            assert!(verify_request(&req, &"x".repeat(601)).is_err(), "{req:?}");
        }
        for rewrite in [RewriteBlock::Clean, RewriteBlock::Persona(PersonaId::Clean)] {
            let req = request("ok", rewrite, LanguageRule::KeepLanguage("English".into()));
            assert!(verify_request(&req, &output).is_err(), "{req:?}");
        }
    }

    #[test]
    fn fr_7_4_templates_and_custom_prompts_may_build_a_document_from_a_few_words() {
        for rewrite in [
            RewriteBlock::Template(TemplateId::BlogDraft),
            RewriteBlock::Custom("Expand this into a full proposal.".into()),
        ] {
            let req = request("remote work", rewrite, LanguageRule::KeepSpeaker);
            assert!(verify_request(&req, &"x".repeat(8_000)).is_ok(), "{req:?}");
            assert!(verify_request(&req, &"x".repeat(8_001)).is_err(), "{req:?}");
        }
    }

    #[test]
    fn fr_7_4_a_repeated_placeholder_must_be_kept_as_often_as_it_was_spoken() {
        let input = "send ⟦S0⟧ to Bob and ⟦S0⟧ to Ann";
        assert!(verify(input, "Send ⟦S0⟧ to Bob and ⟦S0⟧ to Ann.").is_ok());
        assert!(verify(input, "Send ⟦S0⟧ to Bob and to Ann.").is_err());
        assert!(verify(input, "Send ⟦S0⟧ ⟦S0⟧ ⟦S0⟧.").is_err());
    }

    #[test]
    fn fr_7_4_rejects_placeholders_that_were_not_in_the_input() {
        assert!(verify("insert ⟦S0⟧ here", "Insert ⟦S0⟧ here ⟦S1⟧").is_err());
        assert!(verify("plain words only", "Plain ⟦S0⟧ words").is_err());
    }

    #[test]
    fn fr_7_4_accepts_nonempty_bounded_output_with_each_placeholder_once() {
        assert!(verify("put ⟦S0⟧ then ⟦S1⟧", "Put ⟦S0⟧ then ⟦S1⟧.").is_ok());
    }

    #[test]
    fn fr_7_4_rejects_missing_duplicate_empty_and_runaway_outputs() {
        for output in ["", "missing", "⟦S0⟧ ⟦S0⟧", &"x".repeat(17)] {
            assert!(
                verify("abc ⟦S0⟧", output).is_err(),
                "must reject {output:?}"
            );
        }
    }
}
