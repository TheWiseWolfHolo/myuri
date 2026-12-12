//! Finite wire transformations for OpenAI-compatible chat. Developer-side
//! conversion produces data only. Neither executable code nor arbitrary JSON
//! paths from a provider are evaluated by the desktop client.
use super::{Mapping, Model, set};
use crate::config::{Api, Reasoning};
use serde_json::{Value, json};

fn allowed(field: &str) -> bool {
    matches!(
        field,
        "reasoning_effort"
            | "reasoning.effort"
            | "reasoning.enabled"
            | "reasoning_format"
            | "reasoning_summary"
            | "include_reasoning"
            | "reasoning_split"
            | "reasoning_history"
            | "think"
            | "thinking"
            | "thinking.enabled"
            | "thinking.type"
            | "thinking.budget_tokens"
            | "thinking.keep"
            | "enable_thinking"
            | "thinking_budget"
            | "chat_template_kwargs.enable_thinking"
            | "chat_template_kwargs.thinking"
            | "chat_template_kwargs.thinking_budget"
            | "chat_template_kwargs.preserve_thinking"
            | "chat_template_kwargs.clear_thinking"
            | "chat_template_kwargs.reasoning_budget"
            | "skip_special_tokens"
            | "max_tokens"
            | "max_completion_tokens"
            | "temperature"
            | "top_p"
            | "diffusing"
    )
}

fn apply(body: &mut Value, map: &Mapping) -> Result<(), String> {
    for (key, value) in map {
        set(body, key, value.clone())?;
    }
    Ok(())
}

impl Model {
    pub(super) fn validate_controls(&self, api: Option<Api>) -> Result<(), String> {
        if let Some(values) = &self.temperature_allowed
            && (values.is_empty()
                || values.len() > 16
                || values.iter().any(|v| !(0.0..=2.).contains(v))
                || self.temperature_range.is_some()
                || self.temperature_zero.is_some())
        {
            return Err("温度可选值需在 0 到 2 之间，不能同时声明范围或零值替换".into());
        }
        if self.temperature_zero.is_some_and(|v| !(0.0..=2.).contains(&v)) {
            return Err("零温度的替代值应在 0 到 2 之间".into());
        }
        if (self.temperature_allowed.is_some() || self.temperature_zero.is_some() || self.temperature_range.is_some())
            && (self.by_effort.is_empty() || self.temperature != Some(true))
        {
            return Err("温度映射仅用于明确支持温度的分档适配".into());
        }
        if let Some([low, high]) = self.temperature_range
            && (api != Some(Api::ChatCompletions)
                || !low.is_finite()
                || !high.is_finite()
                || low > high
                || low < 0.
                || high > 2.
                || self.temperature == Some(false))
        {
            return Err("温度范围应在 0 到 2 之间，且仅适用于允许温度的聊天接口".into());
        }
        if self.by_effort.is_empty() {
            return Ok(());
        }
        if api != Some(Api::ChatCompletions)
            || self.efforts.is_none()
            || !self.parameters.is_empty()
            || self.budget.is_some()
            || self.by_effort.len() != Reasoning::ALL.len() + 1
            || !self.by_effort.contains_key("default")
            || !Reasoning::ALL.iter().all(|r| self.by_effort.contains_key(r.as_str()))
        {
            return Err("分档映射需指定 Chat Completions、可选档位、默认分支和七种思考输入，不能叠加静态参数".into());
        }
        for map in self.by_effort.values() {
            for (key, value) in map {
                if !allowed(key)
                    || value.is_array()
                    || value.is_object()
                    || value
                        .as_str()
                        .is_some_and(|s| s.len() > 64 || s.chars().any(char::is_control))
                {
                    return Err(format!("分档映射不支持此字段或值 {key}"));
                }
            }
            apply(&mut json!({}), map)?;
        }
        Ok(())
    }

    pub(super) fn apply_controls(&self, body: &mut Value) -> Result<(), String> {
        if !self.by_effort.is_empty() {
            let raw = body
                .as_object_mut()
                .ok_or("聊天请求不是对象")?
                .remove("reasoning_effort");
            let level = match raw.as_ref() {
                None => "default",
                Some(value) => value.as_str().ok_or("无效思考档位")?,
            };
            apply(body, self.by_effort.get(level).ok_or("适配没有对应思考档位")?)?;
        }
        if let Some(value) = body["temperature"].as_f64() {
            if self
                .temperature_allowed
                .as_ref()
                .is_some_and(|allowed| !allowed.contains(&value))
            {
                body.as_object_mut().ok_or("无效的请求格式")?.remove("temperature");
            } else if self.temperature_zero.is_some() || self.temperature_range.is_some() {
                let value = if value == 0.0 {
                    self.temperature_zero.unwrap_or(value)
                } else {
                    value
                };
                let [low, high] = self.temperature_range.unwrap_or([0., 2.]);
                body["temperature"] = json!(value.clamp(low, high));
            }
        }
        Ok(())
    }

    pub fn equivalent_level(&self, wanted: Reasoning) -> Option<Reasoning> {
        let expected = self.by_effort.get(wanted.as_str())?;
        self.efforts
            .as_ref()?
            .iter()
            .copied()
            .find(|level| self.by_effort.get(level.as_str()) == Some(expected))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::Manifest;

    fn sample() -> Value {
        let mut result = json!({
            "schema":1, "name":"test", "id":"replay", "version":"1.0.0",
            "chat":"chat_completions","auth":"bearer",
            "models":{"m":{"temperature":true,"temperature_range":[0.5,1.0],"efforts":["low","high"],"by_effort":{"default":{}}}}
        });
        for effort in Reasoning::ALL {
            result["models"]["m"]["by_effort"][effort.as_str()] =
                json!({"reasoning.effort": if effort >= Reasoning::Medium {"high"} else {"low"}});
        }
        result
    }

    #[test]
    fn mappings_override_nearest_and_leave_material_untouched() {
        let plugin = serde_json::from_value::<Manifest>(sample()).unwrap();
        plugin.validate().unwrap();
        let rule = &plugin.models["m"];
        assert_eq!(rule.equivalent_level(Reasoning::Medium), Some(Reasoning::High));
        let mut request = json!({"reasoning_effort":"medium","temperature":0.05,"messages":["private"],"tools":[{}]});
        rule.apply_controls(&mut request).unwrap();
        assert_eq!(
            request,
            json!({"reasoning":{"effort":"high"},"temperature":0.5,"messages":["private"],"tools":[{}]})
        );
        let mut unspecified = json!({"temperature":1.8});
        rule.apply_controls(&mut unspecified).unwrap();
        assert_eq!(unspecified, json!({"temperature":1.0}));
        assert!(rule.apply_controls(&mut json!({"reasoning_effort":"unknown"})).is_err());
    }

    #[test]
    fn an_omitted_temperature_is_not_zero() {
        let mut source = sample();
        source["models"]["m"]["temperature_range"] = json!([0., 1.]);
        source["models"]["m"]["temperature_zero"] = json!(0.01);
        let plugin = serde_json::from_value::<Manifest>(source.clone()).unwrap();
        plugin.validate().unwrap();
        let rule = &plugin.models["m"];
        for (mut input, expected) in [
            (json!({}), json!({})),
            (json!({"temperature":0}), json!({"temperature":0.01})),
            (json!({"temperature":0.001}), json!({"temperature":0.001})),
        ] {
            rule.apply_controls(&mut input).unwrap();
            assert_eq!(input, expected);
        }
        source["models"]["m"]["temperature_range"] = Value::Null;
        source["models"]["m"]["temperature_zero"] = Value::Null;
        source["models"]["m"]["temperature_allowed"] = json!([1.]);
        let plugin = serde_json::from_value::<Manifest>(source).unwrap();
        plugin.validate().unwrap();
        let mut input = json!({"temperature":0.3});
        plugin.models["m"].apply_controls(&mut input).unwrap();
        assert_eq!(input, json!({}));
    }

    #[test]
    fn incomplete_tables_and_unsafe_fields_are_rejected_before_activation() {
        for invalid in [
            "input",
            "messages.0",
            "tools",
            "system",
            "store",
            "url",
            "model",
            "previous_response_id",
            "headers.authorization",
            "background",
            "service_tier",
        ] {
            let mut source = sample();
            source["models"]["m"]["by_effort"]["high"][invalid] = true.into();
            assert!(serde_json::from_value::<Manifest>(source).unwrap().validate().is_err());
        }
        let mut source = sample();
        source["models"]["m"]["by_effort"]
            .as_object_mut()
            .unwrap()
            .remove("none");
        assert!(serde_json::from_value::<Manifest>(source).unwrap().validate().is_err());
    }
}
