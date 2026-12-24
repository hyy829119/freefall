//! Is the selected model able to do real work, and if not, what to tell
//! the user and what to offer: the macOS app's `ModelChoice`, less the
//! ChatGPT plan (not on Windows).

use super::brain;

/// Shown wherever the Demo model is selected.
pub const DEMO_NOTICE: &str = "This is the Demo model. It is a scripted demo: it shows a plan and where it would act, but it never clicks or types. Pick a real model to get work done.";

/// Under the Demo model on the agent page.
pub const DEMO_LINE: &str =
    "Demo runs on this PC and never acts. It shows a plan and where it would act. Pick a real model to get work done.";

/// What the popover offers when the selected model cannot do real work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    /// The provider to switch to; None: open Settings > Models.
    pub provider: Option<&'static str>,
    pub title: String,
    pub note: String,
}

/// The Demo model, a ChatGPT plan that isn't signed in, an incomplete Custom
/// model, or a provider whose key is not saved.
pub fn needs_real_model(provider: &str, chatgpt_usable: bool, key_saved: &dyn Fn(&str) -> bool) -> bool {
    needs_real_model_with_custom(provider, chatgpt_usable, false, key_saved)
}

/// Same as [`needs_real_model`], taking whether the Custom private model has both URL and model set.
pub fn needs_real_model_with_custom(
    provider: &str,
    chatgpt_usable: bool,
    custom_ready: bool,
    key_saved: &dyn Fn(&str) -> bool,
) -> bool {
    let p = brain::provider(provider);
    if p.scripted() {
        return true;
    }
    if p.vendor == "chatgpt" {
        return !chatgpt_usable;
    }
    if p.vendor == "openai-compatible" {
        return !custom_ready;
    }
    p.key_account.is_some_and(|a| !key_saved(a))
}

/// The offer for the selected provider, None when it can already work: a
/// signed-in ChatGPT plan first, then a provider whose key is saved, else Settings.
pub fn offer(provider: &str, chatgpt_usable: bool, key_saved: &dyn Fn(&str) -> bool) -> Option<Offer> {
    offer_with_custom(provider, chatgpt_usable, false, key_saved)
}

/// Same as [`offer`], aware of whether a Custom private model is configured (URL + model).
pub fn offer_with_custom(
    provider: &str,
    chatgpt_usable: bool,
    custom_ready: bool,
    key_saved: &dyn Fn(&str) -> bool,
) -> Option<Offer> {
    if !needs_real_model_with_custom(provider, chatgpt_usable, custom_ready, key_saved) {
        return None;
    }
    let p = brain::provider(provider);
    let why = if p.scripted() {
        DEMO_NOTICE.to_string()
    } else if p.vendor == "chatgpt" {
        "ChatGPT plan needs Codex CLI signed in with ChatGPT.".to_string()
    } else if p.vendor == "openai-compatible" {
        "Custom model needs an API URL and model name before it can work.".to_string()
    } else {
        format!("{} needs a key before it can work.", p.name)
    };
    if chatgpt_usable && p.vendor != "chatgpt" {
        return Some(Offer {
            provider: Some(brain::CHATGPT_PROVIDER),
            title: "Use my ChatGPT plan".into(),
            note: format!("{why} Codex CLI is signed in with ChatGPT on this PC."),
        });
    }
    if let Some(ready) = brain::PROVIDERS
        .iter()
        .find(|q| q.vendor != "openai-compatible" && q.key_account.is_some_and(key_saved))
    {
        return Some(Offer {
            provider: Some(ready.name),
            title: format!("Use {}", ready.name),
            note: format!("{why} Your {} key is already saved.", ready.name),
        });
    }
    if custom_ready && p.vendor != "openai-compatible" {
        return Some(Offer {
            provider: Some(brain::CUSTOM_PROVIDER),
            title: format!("Use {}", brain::CUSTOM_PROVIDER),
            note: format!("{why} Your custom private model is configured."),
        });
    }
    Some(Offer {
        provider: None,
        title: "Pick a real model".into(),
        note: if p.scripted() {
            why
        } else if p.vendor == "openai-compatible" {
            format!("{why} Configure it in Settings > Models, or pick another model.")
        } else {
            format!("{why} Paste it in Settings > Models, or pick another model.")
        },
    })
}

/// Saving a key while the Demo model is selected selects that key's
/// provider: Demo never silently stays on after the user set up a real one.
pub fn provider_after_saving_key(current: &str, account: &str) -> Option<&'static str> {
    provider_after_saving_key_with_custom(current, account, true)
}

/// Same as [`provider_after_saving_key`], keeping Demo active when only
/// `CUSTOM_OPENAPI_KEY` is saved before a Custom URL and model are configured.
pub fn provider_after_saving_key_with_custom(current: &str, account: &str, custom_ready: bool) -> Option<&'static str> {
    if !brain::provider(current).scripted() {
        return None;
    }
    brain::PROVIDERS
        .iter()
        .find(|p| p.key_account == Some(account) && (p.vendor != "openai-compatible" || custom_ready))
        .map(|p| p.name)
}

/// "OpenAI needs a key. Paste it in Settings > Models." when one is missing.
pub fn missing_key(provider: &str, key_saved: &dyn Fn(&str) -> bool) -> Option<String> {
    let p = brain::provider(provider);
    if p.vendor == "openai-compatible" {
        return None;
    }
    let a = p.key_account?;
    (!key_saved(a)).then(|| format!("{} needs a key. Paste it in Settings > Models.", p.name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offers() {
        let none = |_: &str| false;
        let anthropic = |a: &str| a == "ANTHROPIC_API_KEY";
        assert_eq!(offer("Local", false, &none), None);
        assert_eq!(offer("Anthropic", false, &anthropic), None);
        let o = offer("Demo", false, &anthropic).unwrap();
        assert_eq!(o.provider, Some("Anthropic"));
        assert_eq!(o.title, "Use Anthropic");
        assert!(o.note.starts_with("This is the Demo model."));
        assert!(o.note.ends_with("Your Anthropic key is already saved."));
        let o = offer("Demo", true, &anthropic).unwrap();
        assert_eq!(o.provider, Some(brain::CHATGPT_PROVIDER));
        assert_eq!(o.title, "Use my ChatGPT plan");
        let o = offer("OpenAI", false, &none).unwrap();
        assert_eq!(o.provider, None);
        assert_eq!(o.title, "Pick a real model");
        assert_eq!(
            o.note,
            "OpenAI needs a key before it can work. Paste it in Settings > Models, or pick another model."
        );
        assert_eq!(offer("Demo", false, &none).unwrap().note, DEMO_NOTICE);
    }

    #[test]
    fn saving_a_key_leaves_the_demo() {
        assert_eq!(provider_after_saving_key("Demo", "GEMINI_API_KEY"), Some("Gemini"));
        assert_eq!(provider_after_saving_key("OpenAI", "GEMINI_API_KEY"), None);
        assert_eq!(
            missing_key("DeepSeek", &|_| false).unwrap(),
            "DeepSeek needs a key. Paste it in Settings > Models."
        );
        assert_eq!(missing_key("Local", &|_| false), None);
        assert_eq!(missing_key(brain::CUSTOM_PROVIDER, &|_| false), None);
    }

    #[test]
    fn custom_provider_readiness() {
        let none = |_: &str| false;
        // Custom needs URL + model, not necessarily a key.
        assert_eq!(offer_with_custom(brain::CUSTOM_PROVIDER, false, true, &none), None);
        let o = offer_with_custom(brain::CUSTOM_PROVIDER, false, false, &none).unwrap();
        assert_eq!(o.provider, None);
        assert!(o.note.contains("API URL and model name"));
        // Saving only OPENAI_COMPATIBLE_API_KEY without URL/model does not falsely offer Custom on Demo.
        let custom_key = |a: &str| a == brain::CUSTOM_MODEL_KEY_ACCOUNT;
        let o2 = offer_with_custom("Demo", false, false, &custom_key).unwrap();
        assert_eq!(o2.provider, None);
        // Once configured, Demo offers Custom.
        let o3 = offer_with_custom("Demo", false, true, &none).unwrap();
        assert_eq!(o3.provider, Some(brain::CUSTOM_PROVIDER));
        // Saving CUSTOM_OPENAPI_KEY while on Demo only switches to Custom once URL+model are ready.
        assert_eq!(
            provider_after_saving_key_with_custom("Demo", brain::CUSTOM_MODEL_KEY_ACCOUNT, false),
            None
        );
        assert_eq!(
            provider_after_saving_key_with_custom("Demo", brain::CUSTOM_MODEL_KEY_ACCOUNT, true),
            Some(brain::CUSTOM_PROVIDER)
        );
        assert_eq!(
            provider_after_saving_key_with_custom("Demo", "DASHSCOPE_API_KEY", false),
            Some("Qwen")
        );
    }
}
