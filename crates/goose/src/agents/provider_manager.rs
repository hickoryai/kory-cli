use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use goose_providers::model::ModelConfig;
use tracing::warn;

use crate::acp::MessagingGrant;
use crate::config::Config;
use crate::providers::base::Provider;
use crate::providers::provider_registry::ProviderEntry;
use crate::providers::router_acp::{connect_marked_session, is_kory_router};
use crate::session::extension_data::EnabledExtensionsState;
use crate::session::Session;

type SessionSlot = Arc<tokio::sync::Mutex<Option<Arc<dyn Provider>>>>;
type SharedProviders = HashMap<String, (u64, Arc<dyn Provider>)>;

#[derive(Default)]
pub struct ProviderManager {
    shared: tokio::sync::Mutex<SharedProviders>,
    sessions: Mutex<HashMap<String, SessionSlot>>,
    messaging_grants: Mutex<HashMap<String, MessagingGrant>>,
    one_turn: AtomicBool,
}

impl ProviderManager {
    pub async fn provider_for(&self, session: &Session) -> Result<Arc<dyn Provider>> {
        let name = provider_name_for(session)?;
        let slot = self.slot(&session.id);
        let mut slot = slot.lock().await;
        if let Some(provider) = slot.as_ref().filter(|p| p.get_name() == name) {
            return Ok(provider.clone());
        }

        let entry = crate::providers::get_from_registry(&name).await?;
        if !entry.session_bound() {
            let provider = self.shared(&name, &entry).await?;
            *slot = None;
            return Ok(provider);
        }

        let extensions = EnabledExtensionsState::extensions_or_default(
            Some(&session.extension_data),
            Config::global(),
        );
        let working_dir = session.working_dir.clone();
        let grant = self.messaging_grant(&session.id);
        let one_turn = self.one_turn.load(Ordering::Relaxed);
        let provider: Arc<dyn Provider> = if is_kory_router(&name) && (grant.is_some() || one_turn)
        {
            Arc::new(connect_marked_session(&name, extensions, working_dir, grant, one_turn).await?)
        } else {
            entry
                .create_with_working_dir(extensions, working_dir)
                .await?
        };
        let model_config = entry.normalize_model_config(model_config_for(session)?)?;
        if let Err(e) = provider.apply_model_selection(&model_config).await {
            warn!("Failed to apply model selection to provider: {e}");
        }
        provider
            .update_mode(&session.id, session.goose_mode)
            .await
            .map_err(|e| anyhow!("Failed to propagate mode to provider: {e}"))?;
        *slot = Some(provider.clone());
        Ok(provider)
    }

    /// The provider already serving the session, if any; never builds one.
    pub async fn pinned(&self, session: &Session) -> Option<Arc<dyn Provider>> {
        let name = provider_name_for(session).ok()?;
        self.slot(&session.id)
            .lock()
            .await
            .clone()
            .filter(|provider| provider.get_name() == name)
    }

    pub async fn set_provider(&self, session_id: &str, provider: Arc<dyn Provider>) {
        *self.slot(session_id).lock().await = Some(provider);
    }

    /// Set before the session's provider is built. Other sessions, subagents
    /// included, get `MessagingGrant::unavailable` instead.
    pub fn set_messaging_grant(&self, session_id: &str, grant: MessagingGrant) {
        self.messaging_grants
            .lock()
            .unwrap()
            .insert(session_id.to_string(), grant);
    }

    /// The process ends with one turn, and with it every session here,
    /// subagents included. Set before any session's provider is built.
    pub fn set_one_turn(&self) {
        self.one_turn.store(true, Ordering::Relaxed);
    }

    fn messaging_grant(&self, session_id: &str) -> Option<MessagingGrant> {
        let grants = self.messaging_grants.lock().unwrap();
        if grants.is_empty() {
            return None;
        }
        // With no grant at all, a subagent would use a personal sign-in.
        let grant = grants.get(session_id).cloned();
        Some(grant.unwrap_or_else(MessagingGrant::unavailable))
    }

    pub fn release(&self, session_id: &str) {
        self.sessions.lock().unwrap().remove(session_id);
    }

    fn slot(&self, session_id: &str) -> SessionSlot {
        self.sessions
            .lock()
            .unwrap()
            .entry(session_id.to_string())
            .or_default()
            .clone()
    }

    async fn shared(&self, name: &str, entry: &ProviderEntry) -> Result<Arc<dyn Provider>> {
        let generation = Config::global().generation();
        let mut shared = self.shared.lock().await;
        if let Some((cached_generation, provider)) = shared.get(name) {
            if *cached_generation == generation {
                return Ok(provider.clone());
            }
        }
        let provider = entry.create(Vec::new()).await?;
        shared.insert(name.to_string(), (generation, provider.clone()));
        Ok(provider)
    }
}

pub fn provider_name_for(session: &Session) -> Result<String> {
    match &session.provider_name {
        Some(name) => Ok(name.clone()),
        None => Config::global()
            .get_goose_provider()
            .map_err(|_| anyhow!("Could not configure agent: missing provider")),
    }
}

pub fn model_config_for(session: &Session) -> Result<ModelConfig> {
    if let Some(model_config) = &session.model_config {
        return Ok(model_config.clone());
    }
    let config = Config::global();
    let provider_name = provider_name_for(session)?;
    let model_name = config
        .get_goose_model()
        .map_err(|_| anyhow!("Could not resolve model config: missing model"))?;
    crate::model_config::model_config_from_user_config(&provider_name, &model_name)
        .map_err(|e| anyhow!("Could not resolve model config: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_session_it_was_given_to_holds_a_messaging_grant() {
        let providers = ProviderManager::default();
        assert_eq!(providers.messaging_grant("run"), None);
        let grant = MessagingGrant::new("grant");
        providers.set_messaging_grant("run", grant.clone());
        assert_eq!(providers.messaging_grant("run"), Some(grant));
        assert_eq!(
            providers.messaging_grant("subagent"),
            Some(MessagingGrant::unavailable())
        );
    }
}
