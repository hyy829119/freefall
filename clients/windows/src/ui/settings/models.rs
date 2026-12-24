//! Settings > Models tab layout (cloud/local providers, custom private endpoint, local grounding, API keys).

use super::{Ctl, Facts, Form, Trailing, View};
use crate::ui::brain;
use crate::ui::choice;
use crate::ui::draw::{FieldId, Hit, Setting};
use crate::ui::grounding_models::{GroundingModelState, LOCAL_GROUNDING_MODELS, grounding_model_label};
use crate::ui::model::{Model, Status};
use crate::ui::store::Settings;
use crate::ui::theme::Palette;

pub(super) fn layout(f: &mut Form<'_>, settings: &Settings, model: &Model, facts: &Facts<'_>, v: &View, p: &Palette) {
    let (word, dot) = match model.status {
        Status::Connected => ("Connected", p.landed),
        Status::Connecting => ("Connecting", p.hold),
        Status::Unreachable => ("Not reachable", p.cutaway),
        Status::Off => ("Not connected", p.ink3),
    };
    section!(f, "Brain", {
        let mut controls = vec![
            Ctl::Status { text: word, dot },
            Ctl::Field {
                id: FieldId::BrainUrl,
                w: 220.0,
                secret: false,
                mono: true,
                placeholder: "ws://127.0.0.1:8765/v1/session",
                value: v.brain_url_draft.as_deref().unwrap_or(&settings.brain),
            },
        ];
        if model.status == Status::Unreachable {
            controls.push(Ctl::Link {
                text: "Retry",
                hit: Hit::Retry,
            });
        }
        f.row("Brain", None, Trailing::Controls(controls));
        f.row(
            "Start the brain automatically",
            Some("When nothing answers at a local brain URL, Freefall starts one with your model and keys."),
            Trailing::Switch(settings.start_brain, Some(Setting::StartBrain)),
        );
        let is_custom = brain::is_custom_provider(&settings.provider);
        if is_custom {
            let raw_label = if !settings.custom_model_alias.trim().is_empty() {
                settings.custom_model_alias.trim()
            } else if !settings.effective_custom_model().is_empty() {
                settings.effective_custom_model()
            } else {
                "Not configured"
            };
            let short_label: String = if raw_label.chars().count() > 14 {
                format!("{}\u{2026}", raw_label.chars().take(13).collect::<String>())
            } else {
                raw_label.to_string()
            };
            let (st_text, st_dot) = if settings.custom_model_ready() {
                (short_label.as_str(), p.landed)
            } else {
                ("Not configured", p.hold)
            };
            f.row(
                "Provider and model",
                None,
                Trailing::Controls(vec![
                    Ctl::Status {
                        text: st_text,
                        dot: st_dot,
                    },
                    Ctl::Popup {
                        text: brain::provider(&settings.provider).name,
                        w: 130.0,
                        mono: false,
                        hit: Hit::PickProvider,
                    },
                ]),
            );
        } else {
            f.row(
                "Provider and model",
                None,
                Trailing::Controls(vec![
                    Ctl::Popup {
                        text: brain::provider(&settings.provider).name,
                        w: 124.0,
                        mono: false,
                        hit: Hit::PickProvider,
                    },
                    Ctl::Field {
                        id: FieldId::Model,
                        w: 148.0,
                        secret: false,
                        mono: true,
                        placeholder: brain::provider(&settings.provider).default_model,
                        value: v.model_draft.as_deref().unwrap_or(&settings.model),
                    },
                ]),
            );
        }
        if settings.provider == brain::CHATGPT_PROVIDER {
            let chat_note = facts.chatgpt.summary();
            f.row(
                "ChatGPT plan",
                Some(chat_note),
                Trailing::Button("Check sign-in", Hit::CheckChatGpt),
            );
        }
    });
    if brain::is_custom_provider(&settings.provider) {
        let url_val = v.custom_url_draft.as_deref().unwrap_or(&settings.custom_model_url);
        let alias_val = v.custom_alias_draft.as_deref().unwrap_or(&settings.custom_model_alias);
        let model_val = v
            .custom_model_draft
            .as_deref()
            .unwrap_or(settings.effective_custom_model());
        section!(f, "Custom private model", {
            f.row(
                "API URL",
                Some("OpenAI-compatible base URL (/v1 is added automatically when omitted)."),
                Trailing::Controls(vec![Ctl::Field {
                    id: FieldId::CustomModelUrl,
                    w: 310.0,
                    secret: false,
                    mono: true,
                    placeholder: "https://api.example.com/v1",
                    value: url_val,
                }]),
            );
            if let Some(err) = v.custom_url_error.as_deref() {
                f.error_row(err);
            }
            f.row(
                "Allow HTTP (unencrypted)",
                Some("Allow http:// for private or LAN servers. Leave off to require https://."),
                Trailing::Switch(settings.custom_allow_http, Some(Setting::CustomAllowHttp)),
            );
            f.row(
                "Model alias",
                Some("Display name shown in Freefall (optional)."),
                Trailing::Controls(vec![Ctl::Field {
                    id: FieldId::CustomModelAlias,
                    w: 310.0,
                    secret: false,
                    mono: false,
                    placeholder: "My private model",
                    value: alias_val,
                }]),
            );
            f.row(
                "Model name",
                Some("Exact model ID sent to the API."),
                Trailing::Controls(vec![Ctl::Field {
                    id: FieldId::Model,
                    w: 310.0,
                    secret: false,
                    mono: true,
                    placeholder: "Model ID (required)",
                    value: model_val,
                }]),
            );
        });
    }
    if let Some(note) = facts.brain_note {
        f.y -= 8.0;
        f.note(note);
        f.y += 12.0;
    }
    if brain::provider(&settings.provider).scripted() {
        f.y -= 8.0;
        f.note(choice::DEMO_NOTICE);
        f.y += 12.0;
    }
    let accounts = brain::key_accounts();
    let account = accounts[v.key_account.min(accounts.len() - 1)];
    let key_saved = (facts.key_saved)(account);
    section!(f, "API keys", {
        f.row(
            "Key",
            None,
            Trailing::Controls(vec![Ctl::Popup {
                text: account,
                w: 200.0,
                mono: true,
                hit: Hit::PickKeyAccount,
            }]),
        );
        if key_saved && !v.draft.replacing {
            f.row(
                "Saved in Credential Manager",
                None,
                Trailing::Controls(vec![
                    Ctl::Button {
                        text: "Replace",
                        hit: Hit::ReplaceKey,
                        enabled: true,
                    },
                    Ctl::Button {
                        text: "Remove",
                        hit: Hit::RemoveKey,
                        enabled: true,
                    },
                ]),
            );
        } else {
            let field_w = if key_saved {
                f.w - 24.0 - 156.0
            } else {
                f.w - 24.0 - 84.0
            };
            let mut key_ctls = vec![
                Ctl::Field {
                    id: FieldId::Key,
                    w: field_w,
                    secret: true,
                    mono: false,
                    placeholder: "Paste the key",
                    value: &v.draft.value,
                },
                Ctl::Button {
                    text: "Save",
                    hit: Hit::SaveKey,
                    enabled: v.draft.can_save(),
                },
            ];
            if key_saved {
                key_ctls.push(Ctl::Button {
                    text: "Cancel",
                    hit: Hit::CancelKeyReplace,
                    enabled: true,
                });
            }
            f.row("", None, Trailing::Controls(key_ctls));
        }
        if v.draft.save_failed {
            f.row("Could not save to Credential Manager. Try again.", None, Trailing::None);
        }
    });
    f.y -= 8.0;
    f.note("Keys stay in Windows Credential Manager. Freefall hands the selected model's key (and the OpenAI key, for voice and the safety check) only to the brain it starts on this PC, as that process's environment: never over the network, never to files or logs. Saving a key or changing the model restarts that brain.");
    f.y += 12.0;
    section!(f, "Reasoning", {
        f.row(
            "Reasoning effort",
            Some("Lower effort answers faster; Off skips extra thinking when supported."),
            Trailing::Controls(vec![Ctl::Popup {
                text: settings.reasoning_effort.title(),
                w: 140.0,
                mono: false,
                hit: Hit::PickReasoningEffort,
            }]),
        );
        f.row(
            "Adaptive reasoning",
            Some("Runs fast on routine steps and thinks harder only on risky or confirmed turns."),
            Trailing::Switch(settings.adaptive_reasoning, Some(Setting::AdaptiveReasoning)),
        );
    });
    section!(f, "Visual grounding model (optional)", {
        let active_grounding = settings.grounding_model.trim();
        let active_label = grounding_model_label(active_grounding);
        let active_missing_weights = !active_grounding.is_empty()
            && matches!(
                facts.grounding.state(active_grounding),
                GroundingModelState::Missing | GroundingModelState::Failed(_)
            );
        let active_missing_runtime = !active_grounding.is_empty() && facts.grounding.runtime_ready == Some(false);
        let (active_note, active_dot) = if active_grounding.is_empty() {
            (
                "Optional and off by default: your main model plans and clicks on its own with zero extra VRAM.",
                p.ink3,
            )
        } else if active_missing_weights {
            (
                "Selected, but model files are missing — download or import below (using main model until ready).",
                p.hold,
            )
        } else if active_missing_runtime {
            (
                "Selected, but llama.cpp runtime is not installed yet — click Auto setup below (using main model until ready).",
                p.hold,
            )
        } else {
            (
                "Local llama-server starts on demand to refine click/drag coordinates; falls back to the main model if unavailable.",
                p.landed,
            )
        };
        let active_trailing = if active_grounding.is_empty() {
            Trailing::Text(active_label)
        } else {
            Trailing::Controls(vec![
                Ctl::Status {
                    text: active_label,
                    dot: active_dot,
                },
                Ctl::Button {
                    text: "Turn off",
                    hit: Hit::DisableGroundingModel,
                    enabled: true,
                },
            ])
        };
        f.row("Active grounder", Some(active_note), active_trailing);
        f.row(
            "High-res crop refinement",
            Some("Runs a second zoomed pass on small buttons when a local grounding model is active."),
            Trailing::Switch(settings.grounding_refine, Some(Setting::GroundingRefine)),
        );
        let (rt_note, rt_trailing) = if facts.grounding.setup_running {
            (
                "Downloading prebuilt llama.cpp (llama-server) in a PowerShell window (GitHub first, China mirror fallback).",
                Trailing::Controls(vec![Ctl::Status {
                    text: "Setting up\u{2026}",
                    dot: p.hold,
                }]),
            )
        } else if facts.grounding.runtime_ready == Some(true) {
            (
                "Local llama-server runtime detected (loopback 127.0.0.1 only, starts only when a grounding model is enabled).",
                Trailing::Controls(vec![Ctl::Status {
                    text: "Ready",
                    dot: p.landed,
                }]),
            )
        } else if facts.grounding.runtime_ready == Some(false) {
            (
                facts.grounding.setup_error.as_deref().unwrap_or(
                    "Required only if you enable a local grounding model. Auto-detects NVIDIA CUDA or Vulkan/CPU.",
                ),
                Trailing::Controls(vec![Ctl::Button {
                    text: "Auto setup",
                    hit: Hit::SetupLlamaRuntime,
                    enabled: true,
                }]),
            )
        } else {
            (
                "Optional local GGUF runner (llama.cpp) for visual grounding models.",
                Trailing::Text("Checking\u{2026}"),
            )
        };
        f.row("Local grounding runtime (llama.cpp)", Some(rt_note), rt_trailing);
        for (idx, gm) in LOCAL_GROUNDING_MODELS.iter().enumerate() {
            let st = facts.grounding.state(gm.id);
            let partial_pct = facts.grounding.partial_progress(gm.id);
            let active = active_grounding.eq_ignore_ascii_case(gm.id);
            let note = match &st {
                GroundingModelState::Downloading(pct) => {
                    format!("{} \u{00B7} Downloading {}%", gm.size, (pct * 100.0).round() as u32)
                }
                GroundingModelState::Importing(pct) => {
                    format!("{} \u{00B7} Importing {}%", gm.size, (pct * 100.0).round() as u32)
                }
                GroundingModelState::Missing if partial_pct.is_some() => {
                    let pct = partial_pct.unwrap_or(0.0);
                    format!(
                        "{} \u{00B7} Paused at {}% (resumable)",
                        gm.size,
                        (pct * 100.0).round() as u32
                    )
                }
                GroundingModelState::Failed(msg) => format!("{} \u{00B7} {}", gm.size, msg),
                _ => format!("{} \u{00B7} {}", gm.size, gm.note),
            };
            let trailing = match st {
                GroundingModelState::Ready => {
                    let mut ctls = Vec::new();
                    if active {
                        ctls.push(Ctl::Status {
                            text: "Active",
                            dot: p.landed,
                        });
                    } else {
                        ctls.push(Ctl::Button {
                            text: "Use",
                            hit: Hit::UseGroundingModel(idx),
                            enabled: !facts.grounding.is_busy(),
                        });
                    }
                    ctls.push(Ctl::Button {
                        text: "Remove",
                        hit: Hit::RemoveGroundingModel(idx),
                        enabled: !facts.grounding.is_busy(),
                    });
                    Trailing::Controls(ctls)
                }
                GroundingModelState::Downloading(_) | GroundingModelState::Importing(_) => {
                    Trailing::Button("Cancel", Hit::CancelGroundingDownload)
                }
                GroundingModelState::Checking => Trailing::Text("Checking\u{2026}"),
                GroundingModelState::Missing | GroundingModelState::Failed(_) => Trailing::Controls(vec![
                    Ctl::Button {
                        text: if partial_pct.is_some() { "Resume" } else { "Download" },
                        hit: Hit::DownloadGroundingModel(idx),
                        enabled: !facts.grounding.is_busy() && !facts.grounding.no_brain,
                    },
                    Ctl::Button {
                        text: "Import",
                        hit: Hit::ImportGroundingModel(idx),
                        enabled: !facts.grounding.is_busy() && !facts.grounding.no_brain,
                    },
                ]),
            };
            f.row(gm.name, Some(&note), trailing);
        }
    });
    f.y -= 8.0;
    f.note(
        "Completely optional: without a grounding model, Freefall runs normally using your main model. Downloads support resume, try Hugging Face first and fall back to a China mirror automatically.",
    );
    f.y += 12.0;
}
