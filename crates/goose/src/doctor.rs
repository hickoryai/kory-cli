use std::sync::Arc;

use crate::agents::platform_extensions::developer;
use crate::agents::ExtensionConfig;
use crate::config::Config;
use crate::conversation::message::Message;
use crate::providers;
use crate::providers::base::Provider;
use crate::session::extension_data::EnabledExtensionsState;
use crate::session::{
    config_path, latest_llm_log_path, read_capped, read_tail, recent_cli_log_paths, Session,
    SessionManager, SystemInfo,
};
use goose_providers::errors::ProviderError;

pub(crate) const DEVELOPER_EXTENSION_REQUIRED_MESSAGE: &str = "**Kory Doctor**\n\n\
`/doctor` requires the Developer extension, but it is disabled for this session.\n\n\
Enable it for this session and run `/doctor` again:\n\
- CLI: `/builtin developer`\n\
- Desktop: select **Developer** in the session extension selector.";

pub async fn run(session_manager: &SessionManager, session: &Session) -> anyhow::Result<Message> {
    if let Some(message) = require_developer_extension(session) {
        return Ok(message);
    }

    if let Some(msg) = ensure_working_provider(session_manager, &session.id).await? {
        return Ok(msg);
    }

    let info = SystemInfo::collect();
    let extensions: Vec<String> = session_extensions(session)
        .iter()
        .map(ExtensionConfig::name)
        .collect();

    let mut prompt = format!(
        "I ran /doctor because something seems off. Here's my system info:\n\n\
         {}\n\
         Loaded extensions: {}\n\
         Config file: {}\n",
        info.to_text(),
        if extensions.is_empty() {
            "none".to_string()
        } else {
            extensions.join(", ")
        },
        config_path().display(),
    );

    if let Some(path) = recent_cli_log_paths().into_iter().next() {
        if let Some(tail) = read_tail(&path, 50) {
            prompt.push_str(&format!("\nRecent CLI log:\n```\n{}\n```\n", tail));
        }
    }

    if let Some(path) = latest_llm_log_path() {
        if let Some(content) = read_capped(&path, 10_000) {
            prompt.push_str(&format!("\nLast LLM request log:\n```\n{}\n```\n", content));
        }
    }

    prompt.push_str(
        "\nUse your tools to investigate what might be wrong. \
         Check if common developer tools are available (git, etc.) \
         and report what you find.",
    );

    Ok(Message::user().with_text(prompt))
}

fn session_extensions(session: &Session) -> Vec<ExtensionConfig> {
    EnabledExtensionsState::extensions_or_default(Some(&session.extension_data), Config::global())
}

fn require_developer_extension(session: &Session) -> Option<Message> {
    let has_developer = session_extensions(session)
        .iter()
        .any(is_developer_platform_config);

    (!has_developer).then(|| Message::assistant().with_text(DEVELOPER_EXTENSION_REQUIRED_MESSAGE))
}

fn is_developer_platform_config(config: &ExtensionConfig) -> bool {
    matches!(
        config,
        ExtensionConfig::Builtin { .. } | ExtensionConfig::Platform { .. }
    ) && config.key() == developer::EXTENSION_NAME
}

async fn ensure_working_provider(
    _session_manager: &SessionManager,
    _session_id: &str,
) -> anyhow::Result<Option<Message>> {
    let provider_name = crate::providers::router_acp::KORY_PROVIDER_NAME;
    let model_name = crate::acp::ACP_CURRENT_MODEL;
    match try_create_and_test(provider_name, model_name).await {
        Ok(_) => Ok(None),
        Err(error) => Ok(Some(Message::assistant().with_text(format!(
            "**Kory Doctor**\n\n\
             ❌ Built-in router check failed: {}\n\n\
             Run `kory configure` (or `/login` inside a session) to connect or repair your provider accounts.",
            describe_error(&error),
        )))),
    }
}

async fn test_provider(
    provider: &dyn Provider,
    model_config: &goose_providers::model::ModelConfig,
) -> Result<(), ProviderError> {
    let messages = vec![Message::user().with_text("Say 'hello' and nothing else.")];
    crate::session_context::with_session_id(
        Some("doctor-check".to_string()),
        provider.complete(
            model_config,
            "Respond as briefly as possible.",
            &messages,
            &[],
        ),
    )
    .await?;
    Ok(())
}

async fn try_create_and_test(
    provider_name: &str,
    model_name: &str,
) -> Result<(Arc<dyn Provider>, goose_providers::model::ModelConfig), ProviderError> {
    let model_config =
        crate::model_config::model_config_from_user_config(provider_name, model_name)
            .map_err(|e| ProviderError::ExecutionError(e.to_string()))?;

    let provider = providers::create(provider_name, vec![])
        .await
        .map_err(|e| ProviderError::ExecutionError(e.to_string()))?;

    test_provider(provider.as_ref(), &model_config).await?;
    Ok((provider, model_config))
}

fn describe_error(e: &ProviderError) -> String {
    match e {
        ProviderError::NotConfigured => {
            "Provider is not configured. Run `kory configure` to set it up.".to_string()
        }
        ProviderError::Authentication(_) => {
            "Authentication failed — check your API key. Run `kory configure` to update it."
                .to_string()
        }
        ProviderError::CreditsExhausted { top_up_url, .. } => {
            let mut msg = "Credits exhausted.".to_string();
            if let Some(url) = top_up_url {
                msg.push_str(&format!(" Top up at: {}", url));
            }
            msg
        }
        ProviderError::RateLimitExceeded { .. } => {
            "Rate limited — wait a moment and try again.".to_string()
        }
        ProviderError::EndpointNotFound(_) => {
            "Model not found — the model name may be wrong for this provider.".to_string()
        }
        ProviderError::NetworkError(_) => {
            "Network error — check your internet connection.".to_string()
        }
        ProviderError::ServerError(_) => {
            "Provider server error — the service may be temporarily down.".to_string()
        }
        other => format!("{}", other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::extension_data::ExtensionState;

    #[test]
    fn developer_requirement_reads_session_extensions() {
        let mut session = Session::default();
        EnabledExtensionsState::new(Vec::new())
            .to_extension_data(&mut session.extension_data)
            .unwrap();
        assert!(require_developer_extension(&session).is_some());

        EnabledExtensionsState::new(vec![ExtensionConfig::Platform {
            name: developer::EXTENSION_NAME.to_string(),
            description: "Developer tools".to_string(),
            display_name: Some("Developer".to_string()),
            bundled: None,
            available_tools: vec![],
        }])
        .to_extension_data(&mut session.extension_data)
        .unwrap();
        assert!(require_developer_extension(&session).is_none());
    }

    #[test]
    fn custom_extension_named_developer_does_not_satisfy_requirement() {
        let config = ExtensionConfig::stdio(
            developer::EXTENSION_NAME,
            "custom-developer",
            "Unrelated custom extension",
            30_u64,
        );

        assert!(!is_developer_platform_config(&config));
    }
}
