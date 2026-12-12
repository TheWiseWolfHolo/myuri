//! From an assistant to a request on the wire: which provider and model it
//! uses, with which key, and how the request is sent.

use myuri_core::catalog::ModelInfo;
use myuri_core::config::{Api, Assistant, KeyStrategy, ModelRef, Provider, Reasoning, Settings};
use myuri_core::llm::{self, ChatRequest, Event, Turn};

use std::collections::HashMap;
use std::sync::Mutex;

use crate::net::{self, Abort};
use crate::{secrets, vertex};
use sha2::{Digest, Sha256};
use std::sync::Arc;

/// Counts the requests made through each provider, for taking turns among
/// its keys.
fn next_turn(provider: &str) -> usize {
    static TURNS: Mutex<Option<HashMap<String, usize>>> = Mutex::new(None);
    let mut turns = TURNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let turn = turns
        .get_or_insert_with(HashMap::new)
        .entry(provider.to_string())
        .or_insert(0);
    *turn += 1;
    *turn - 1
}

/// Where an assistant's requests go.
#[derive(Clone)]
pub struct Route {
    adapter: Option<Arc<myuri_core::plugins::Adapter>>,
    api: Api,
    base_url: String,
    headers: Vec<(String, String)>,
    /// The keys as the credential store holds them.
    credential: [u8; 32],
    /// The provider's key settings.
    provider: Provider,
    /// Where a sticky conversation starts among the keys.
    seat: usize,
    // All automatic continuations share the accepted key, including across Route clones.
    account: Arc<Mutex<Option<[u8; 32]>>>,
    pub model: String,
    pub provider_id: String,
}

impl Route {
    pub fn origin(&self) -> String {
        url::Url::parse(&self.base_url)
            .map(|u| u.origin().ascii_serialization())
            .unwrap_or_default()
    }

    /// Explains what is missing when the assistant cannot be reached.
    pub fn find(settings: &Settings, providers: &[Provider], assistant: &Assistant) -> Result<Self, String> {
        Self::to(providers, &settings.model_for(assistant)?)
    }

    /// The route to one particular model.
    pub fn to(providers: &[Provider], model: &ModelRef) -> Result<Self, String> {
        Self::bind(providers, model, secrets::read)
    }

    fn bind(
        providers: &[Provider],
        model: &ModelRef,
        read: impl FnOnce(&str) -> Option<String>,
    ) -> Result<Self, String> {
        let provider = providers
            .iter()
            .find(|provider| provider.id == model.provider)
            .ok_or_else(|| format!("供应商 \"{}\" 不在 providers.toml 里", model.provider))?;
        if !provider.enabled {
            return Err(format!("供应商 \"{}\" 被停用了", provider.id));
        }
        let adapter = myuri_core::plugins::chat(provider.plugin.as_deref(), provider.vertex, provider.api)?;
        let base_url = if provider.vertex {
            adapter
                .as_ref()
                .ok_or("未安装 Vertex 适配")?
                .vertex_base(&provider.base_url)?
        } else {
            provider.base_url.clone()
        };
        let stored = read(&provider.id)
            .ok_or_else(|| format!("供应商 \"{0}\" 还没有密钥，用 myuri key {0} 设置", provider.id))?;
        if provider.keys_to_try(&stored, 0).is_empty() {
            return Err(format!("供应商 \"{}\" 的密钥都停用了", provider.id));
        }
        // A sticky conversation takes the next seat once and keeps it.
        let seat = match provider.key_strategy {
            KeyStrategy::Sticky => next_turn(&provider.id),
            _ => 0,
        };
        Ok(Self {
            api: provider.api,
            base_url,
            adapter,
            headers: provider.headers.clone().into_iter().collect(),
            credential: Sha256::digest(stored.as_bytes()).into(),
            seat,
            account: Arc::new(Mutex::new(None)),
            provider: provider.clone(),
            model: model.model.clone(),
            provider_id: provider.id.clone(),
        })
    }

    /// Start a new user request with the latest approved mapping. Tool rounds
    /// retain the cloned route and never re-read the manifest.
    pub fn for_request(&self) -> Result<Self, String> {
        crate::privacy::check(&self.base_url)?;
        let mut next = self.clone();
        if self.provider.key_strategy != KeyStrategy::Sticky {
            next.account = Arc::new(Mutex::new(None));
        }
        if self.adapter.is_some() {
            let adapter = myuri_core::plugins::chat(self.provider.plugin.as_deref(), self.provider.vertex, self.api)?
                .ok_or("适配已移除，请重新选择渠道")?;
            if self.provider.vertex {
                let base = adapter.vertex_base(&self.provider.base_url)?;
                if base != self.base_url {
                    return Err("服务账号目标已变化，请重新选择渠道".into());
                }
            }
            adapter.check_model(&self.model)?;
            next.adapter = Some(adapter);
        }
        Ok(next)
    }

    fn mapped_controls(&self) -> Option<&myuri_core::plugins::Model> {
        self.adapter
            .as_ref()?
            .models
            .get(&self.model)
            .filter(|rule| !rule.by_effort.is_empty())
    }

    // A provider's explicit mapping takes precedence over nearest-neighbour fitting.
    pub fn requested_level(&self, level: Option<Reasoning>, info: Option<&ModelInfo>) -> Option<Reasoning> {
        if self.mapped_controls().is_some() {
            return level;
        }
        match (level, info) {
            (Some(level), Some(info)) => info.fit(level),
            (level, _) => level,
        }
    }

    pub fn display_level(&self, level: Reasoning, levels: &[Reasoning]) -> Reasoning {
        if let Some(rule) = self.mapped_controls() {
            return rule.equivalent_level(level).unwrap_or(level);
        }
        myuri_core::catalog::nearest(levels, level).unwrap_or(level)
    }

    pub fn effective_model(&self) -> &str {
        self.adapter
            .as_ref()
            .and_then(|adapter| adapter.models.get(&self.model))
            .and_then(|rule| rule.alias.as_deref())
            .unwrap_or(&self.model)
    }

    /// A mapping with just an alias or a token limit says nothing about images
    /// or tools. Keep missing capabilities distinct from explicit denials.
    pub fn capabilities(&self, catalog: &myuri_core::catalog::Catalog) -> (Option<bool>, Option<bool>) {
        let exact = catalog.lookup_direct(self.effective_model());
        let rule = self
            .adapter
            .as_ref()
            .and_then(|adapter| adapter.models.get(&self.model));
        (
            rule.and_then(|m| m.vision).or_else(|| exact.map(|m| m.vision)),
            rule.and_then(|m| m.tool_call).or_else(|| exact.map(|m| m.tool_call)),
        )
    }

    pub fn model_info(&self, catalog: &myuri_core::catalog::Catalog) -> Option<ModelInfo> {
        let fallback = catalog.lookup_direct(self.effective_model());
        match &self.adapter {
            Some(a) => a.model_info(&self.model, fallback),
            None => fallback.cloned(),
        }
    }

    pub fn destination_id(&self) -> String {
        let mut id = Sha256::new();
        for part in [self.provider_id.as_str(), self.base_url.as_str(), self.model.as_str()] {
            id.update(part.as_bytes());
            id.update([0]);
        }
        id.update(format!("{:?}{:?}{:?}", self.api, self.provider.plugin, self.headers));
        if let Some(plugin) = &self.adapter {
            id.update(plugin.sha256.as_bytes());
        }
        id.update(self.credential);
        format!("{:x}", id.finalize())
    }

    /// Send a conversation. `on_event` runs on a worker thread; its last
    /// event is always `Done` or `Error`.
    pub fn send(
        &self,
        assistant: &Assistant,
        system: &str,
        turns: &[Turn],
        reasoning: Option<Reasoning>,
        temperature: Option<f32>,
        info: Option<&ModelInfo>,
        tools: &[llm::Tool],
        on_event: impl FnMut(Event) + Send + 'static,
    ) -> Abort {
        let owner = assistant.clone();
        self.send_using(
            system,
            turns,
            reasoning,
            temperature,
            info,
            tools,
            move |id| {
                let dir = crate::config_dir();
                owner.check_grant(&dir)?;
                let providers = myuri_core::config::load_providers(&dir).map_err(|e| e.to_string())?;
                let key = secrets::try_read_in(secrets::NS_CHAT, id)?.ok_or("凭据不可用，已停止本轮")?;
                Ok((providers, key))
            },
            on_event,
        )
    }

    fn authorize(&self, source: &impl Fn(&str) -> Result<(Vec<Provider>, String), String>) -> Result<String, String> {
        let (providers, stored) = source(&self.provider_id)?;
        if !providers.iter().any(|p| p == &self.provider && p.enabled) {
            return Err("渠道配置已变化，请确认接收方并重新选择模型".into());
        }
        if let Some(plugin) = &self.adapter {
            plugin.check_enabled()?;
        }
        if <[u8; 32]>::from(Sha256::digest(stored.as_bytes())) != self.credential {
            return Err("凭据已变化，已停止本轮".into());
        }
        Ok(stored)
    }

    fn send_using(
        &self,
        system: &str,
        turns: &[Turn],
        reasoning: Option<Reasoning>,
        temperature: Option<f32>,
        info: Option<&ModelInfo>,
        tools: &[llm::Tool],
        source: impl Fn(&str) -> Result<(Vec<Provider>, String), String> + Send + Sync + 'static,
        on_event: impl FnMut(Event) + Send + 'static,
    ) -> Abort {
        let reasoning = self.requested_level(reasoning, info);
        let pinned = *self.account.lock().unwrap_or_else(|e| e.into_inner());
        let position = match self.provider.key_strategy {
            KeyStrategy::Fallback => 0,
            KeyStrategy::RoundRobin if pinned.is_none() => next_turn(&self.provider_id),
            KeyStrategy::RoundRobin => 0,
            KeyStrategy::Sticky => self.seat,
        };
        let route = self.clone();
        let final_route = self.clone();
        let source = Arc::new(source);
        let final_source = source.clone();
        let (system, turns, tools, info) = (system.to_owned(), turns.to_vec(), tools.to_vec(), info.cloned());
        net::stream(
            self.api,
            move |index| {
                let stored = route.authorize(source.as_ref())?;
                let keys = route.provider.keys_to_try(&stored, position);
                let key = match pinned {
                    Some(_) if index > 0 => return Ok(None),
                    Some(identity) => keys
                        .into_iter()
                        .find(|key| <[u8; 32]>::from(Sha256::digest(key.as_bytes())) == identity)
                        .ok_or("本轮使用的凭据已停用，请手动重新提交")?,
                    None => match keys.get(index) {
                        Some(key) => *key,
                        None => return Ok(None),
                    },
                };
                let chat = ChatRequest {
                    model: &route.model,
                    system: &system,
                    turns: &turns,
                    reasoning,
                    temperature,
                    info: info.as_ref(),
                    tools: &tools,
                };
                let mut request = llm::build(
                    route.api,
                    &route.base_url,
                    if route.provider.vertex { "" } else { key },
                    &chat,
                );
                if route.api == Api::Responses
                    && url::Url::parse(&route.base_url).is_ok_and(|u| u.host_str() == Some("api.openai.com"))
                {
                    request.body["store"] = false.into();
                }
                request.headers.extend(route.headers.iter().cloned());
                if let Some(plugin) = &route.adapter {
                    plugin.patch_chat(&route.model, &mut request)?;
                }
                if route.provider.vertex {
                    let token = vertex::token("chat", &route.provider_id, &stored, &route.base_url)?;
                    vertex::authorize(&mut request.headers, &token);
                }
                *route.account.lock().unwrap_or_else(|e| e.into_inner()) = Some(Sha256::digest(key.as_bytes()).into());
                Ok(Some(request))
            },
            move || final_route.authorize(final_source.as_ref()).map(drop),
            on_event,
        )
    }
}

#[cfg(test)]
mod tests;
