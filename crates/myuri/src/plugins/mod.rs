//! Desktop entry points for the offline adapter registry.
use myuri_core::{
    config::{Api, ImageProvider},
    plugins,
};
use std::sync::Arc;
pub mod view;

pub fn init() {
    let exe = std::env::current_exe().unwrap_or_default();
    let root = exe.parent().unwrap_or_else(|| std::path::Path::new("")).join("plugins");
    #[cfg(debug_assertions)]
    let root = if root.is_dir() {
        root
    } else {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins")
    };
    plugins::initialize(root, crate::config_dir().join("plugins"));
}

fn image_adapter_id(provider: &ImageProvider) -> &str {
    provider.plugin.as_deref().unwrap_or_else(|| {
        if provider.vertex {
            "vertex"
        } else {
            provider.api.as_str()
        }
    })
}

pub fn image_adapter(provider: &ImageProvider) -> Result<Arc<plugins::Adapter>, String> {
    let adapter = plugins::resolve(image_adapter_id(provider))?;
    if adapter.image.is_none() || adapter.vertex.is_some() != provider.vertex {
        return Err(format!("{} 不支持该生图渠道或认证方式", adapter.name));
    }
    Ok(adapter)
}

pub fn image_catalog(adapter: &plugins::Adapter) -> Api {
    adapter
        .image
        .as_ref()
        .and_then(|i| i.catalog)
        .unwrap_or(match adapter.auth {
            plugins::Auth::GoogleKey | plugins::Auth::GoogleService => Api::Gemini,
            _ => Api::ChatCompletions,
        })
}

/// Stable selection survives reopening the same conversation. Rotation is
/// isolated by purpose and provider, even when their display IDs coincide.
pub fn media_turn(namespace: &str, id: &str, strategy: myuri_core::config::KeyStrategy, session: &str) -> usize {
    use myuri_core::config::KeyStrategy;
    use std::collections::BTreeMap;
    use std::hash::{DefaultHasher, Hash, Hasher};
    use std::sync::{LazyLock, Mutex};
    match strategy {
        KeyStrategy::Fallback => 0,
        KeyStrategy::Sticky => {
            let mut hash = DefaultHasher::new();
            (namespace, id, session).hash(&mut hash);
            hash.finish() as usize
        }
        KeyStrategy::RoundRobin => {
            static TURNS: LazyLock<Mutex<BTreeMap<(String, String), usize>>> = LazyLock::new(Default::default);
            let mut turns = TURNS.lock().unwrap_or_else(|p| p.into_inner());
            let entry = turns.entry((namespace.to_string(), id.to_string())).or_default();
            let turn = *entry;
            *entry = turn.wrapping_add(1);
            turn
        }
    }
}
