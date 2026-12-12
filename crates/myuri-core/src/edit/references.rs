//! Exact model-reference migration. History always retains its original model.
use super::{Field, parse, put};
use crate::config::{self, ModelRef, Purpose};
use toml_edit::Item;

pub struct Migration {
    pub settings: String,
    pub providers: String,
    pub assistants: String,
    pub affected: Vec<String>,
}

pub fn plan(
    purpose: Purpose,
    settings: &str,
    providers: &str,
    assistants: &str,
    old: &str,
    new: &str,
) -> Result<Migration, String> {
    if old == new || ModelRef::parse(old).is_none() {
        return Err("请指定不同的原模型与目标模型".into());
    }
    let target = ModelRef::parse(new).ok_or("模型请写成 渠道ID/模型ID")?;
    let mut profile = parse(settings)?;
    let mut channels = parse(providers)?;
    let mut actions = parse(assistants)?;
    let mut affected = Vec::new();
    let models = providers.trim_start_matches('\u{feff}');
    let mut seen_asr = false;
    let mut seen_tts = false;
    let available = match purpose {
        Purpose::Chat => config::parse_providers(models)?
            .iter()
            .any(|p| p.enabled && p.id == target.provider && p.models.contains(&target.model)),
        Purpose::Images => config::parse_image_providers(models)?
            .iter()
            .any(|p| p.enabled && p.id == target.provider && p.models.contains(&target.model)),
        Purpose::Speech => {
            if let Some(p) = config::parse_speech_providers(models)?
                .iter()
                .find(|p| p.enabled && p.id == target.provider)
            {
                seen_asr = p.asr_models.contains(&target.model);
                seen_tts = p.tts_models.contains(&target.model);
            }
            seen_asr || seen_tts
        }
    };
    if !available {
        return Err("请先把目标模型加入相应用途的已启用渠道".into());
    }
    let section = match purpose {
        Purpose::Chat => "models",
        Purpose::Images => "image",
        Purpose::Speech => "speech",
    };
    if let Some(table) = profile.get_mut(section).and_then(Item::as_table_like_mut) {
        let keys: Vec<String> = table
            .iter()
            .filter(|(_, v)| v.as_str() == Some(old))
            .map(|(name, _)| name.to_owned())
            .collect();
        for key in keys {
            if purpose == Purpose::Speech && (key == "asr" && !seen_asr || key == "tts" && !seen_tts) {
                return Err("目标语音模型用途不符".into());
            }
            put(table, &key, &Field::Text(new.to_owned()));
            affected.push(format!("{section}.{key}"));
        }
    }
    if purpose == Purpose::Chat
        && let Some(entries) = actions.get_mut("assistant").and_then(Item::as_array_of_tables_mut)
    {
        for action in entries.iter_mut() {
            if action.get("model").and_then(Item::as_str) == Some(old) {
                let name = action.get("name").and_then(Item::as_str).unwrap_or("未命名");
                affected.push(format!("助手 {name}"));
                put(action, "model", &Field::Text(new.to_owned()));
            }
        }
    }
    if let Some(fav) = channels.get_mut("favorites").and_then(Item::as_array_mut) {
        let mut exists = fav.iter().any(|item| item.as_str() == Some(new));
        for index in (0..fav.len()).rev() {
            if fav.get(index).and_then(|v| v.as_str()) == Some(old) {
                if exists {
                    fav.remove(index);
                } else {
                    fav.replace(index, new);
                    exists = true;
                }
                affected.push("收藏".into());
            }
        }
    }
    if affected.is_empty() {
        return Err("所选用途中没有这个模型的直接引用".into());
    }
    let result = Migration {
        settings: profile.to_string(),
        providers: channels.to_string(),
        assistants: actions.to_string(),
        affected,
    };
    config::parse_settings(&result.settings)?;
    config::parse_assistants(&result.assistants)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_replacement_is_scoped_and_lists_references() {
        let settings = "[models]\ndefault='z/m'\nfast='z/more'\n[image]\ndefault='z/m'\n";
        let assistants = "[[assistant]]\nname='A'\nmodel='z/m'\n[[assistant]]\nname='B'\nmodel='fast'\n";
        let providers =
            "favorites=['z/m','x/sub/a']\n[[provider]]\nid='x'\nbase_url='https://example.test'\nmodels=['sub/a']";
        let m = plan(Purpose::Chat, settings, providers, assistants, "z/m", "x/sub/a").unwrap();
        assert_eq!(m.affected.len(), 3);
        let next = config::parse_settings(&m.settings).unwrap();
        assert_eq!(next.models["default"], "x/sub/a");
        assert_eq!(next.models["fast"], "z/more");
        assert_eq!(next.image.default.as_deref(), Some("z/m"));
        assert_eq!(
            config::parse_assistants(&m.assistants).unwrap()[1].model.as_deref(),
            Some("fast")
        );
        assert!(!m.providers.contains("z/m"));
    }
}
