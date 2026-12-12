//! Hotkey strings such as `Alt+Space`, parsed into modifier bits and a
//! virtual-key code. The bit values match Win32 `MOD_*` so the app can pass
//! them straight to `RegisterHotKey`.

pub const MOD_ALT: u32 = 0x1;
pub const MOD_CTRL: u32 = 0x2;
pub const MOD_SHIFT: u32 = 0x4;
pub const MOD_WIN: u32 = 0x8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hotkey {
    pub modifiers: u32,
    pub vk: u32,
}

/// Parse a binding. An empty string means "no hotkey" and yields `Ok(None)`.
pub fn parse(binding: &str) -> Result<Option<Hotkey>, String> {
    if binding.trim().is_empty() {
        return Ok(None);
    }
    let mut modifiers = 0;
    let mut vk = None;
    for part in binding.split('+').map(str::trim) {
        let lower = part.to_ascii_lowercase();
        match lower.as_str() {
            "" => return Err(format!("快捷键 \"{binding}\" 里有空的按键")),
            "alt" => modifiers |= MOD_ALT,
            "ctrl" | "control" => modifiers |= MOD_CTRL,
            "shift" => modifiers |= MOD_SHIFT,
            "win" | "super" | "meta" => modifiers |= MOD_WIN,
            key => {
                let code = key_code(key).ok_or_else(|| format!("不认识的按键 \"{part}\""))?;
                if vk.replace(code).is_some() {
                    return Err(format!("快捷键 \"{binding}\" 只能有一个主键"));
                }
            }
        }
    }
    let vk = vk.ok_or_else(|| format!("快捷键 \"{binding}\" 缺少主键"))?;
    let is_function_key = (0x70..=0x87).contains(&vk);
    if modifiers == 0 && !is_function_key {
        return Err(format!("快捷键 \"{binding}\" 至少要带一个 Ctrl、Alt、Shift 或 Win"));
    }
    if modifiers == MOD_SHIFT && ((0x30..=0x5A).contains(&vk) || vk == 0x20 || vk >= 0xBA) {
        return Err(format!("快捷键 \"{binding}\" 会拦截正常输入，请加 Ctrl、Alt 或 Win"));
    }
    if (modifiers == MOD_CTRL && matches!(vk, 0x43 | 0x2D))
        || (modifiers == (MOD_CTRL | MOD_SHIFT) && vk == 0x43)
    {
        return Err(format!("快捷键 \"{binding}\" 与复制选区的按键冲突"));
    }
    Ok(Some(Hotkey { modifiers, vk }))
}

fn key_code(key: &str) -> Option<u32> {
    let mut chars = key.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return match c {
            'a'..='z' => Some(c.to_ascii_uppercase() as u32),
            '0'..='9' => Some(c as u32),
            '`' => Some(0xC0),
            '-' => Some(0xBD),
            '=' => Some(0xBB),
            '[' => Some(0xDB),
            ']' => Some(0xDD),
            '\\' => Some(0xDC),
            ';' => Some(0xBA),
            '\'' => Some(0xDE),
            ',' => Some(0xBC),
            '.' => Some(0xBE),
            '/' => Some(0xBF),
            _ => None,
        };
    }
    if let Some(n) = key.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()) {
        return (1..=24).contains(&n).then(|| 0x70 + n - 1);
    }
    Some(match key {
        "space" => 0x20,
        "tab" => 0x09,
        "enter" | "return" => 0x0D,
        "esc" | "escape" => 0x1B,
        "backspace" => 0x08,
        "delete" | "del" => 0x2E,
        "insert" | "ins" => 0x2D,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" => 0x22,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "plus" => 0xBB,
        _ => return None,
    })
}

/// Optional per-executable restrictions. A rule can turn off a route, but
/// cannot undo a global exclusion, terminal guard or browser guard.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AppRule {
    pub exe: String,
    pub deny_read: bool,
    pub disable_gesture: bool,
    pub no_copy: bool,
    pub no_ctrl_c: bool,
    pub no_uia: bool,
    pub hold_ms: Option<u64>,
    pub move_tolerance: Option<i32>,
}

#[derive(Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppRules {
    #[serde(default)]
    app: Vec<AppRule>,
}

impl AppRules {
    pub fn parse(source: &str) -> Result<Self, String> {
        let mut rules: Self = toml::from_str(source.trim_start_matches('\u{feff}'))
            .map_err(|_| "app-rules.toml 格式无效")?;
        let mut seen = std::collections::BTreeSet::new();
        for rule in &mut rules.app {
            rule.exe = rule.exe.trim().to_lowercase();
            if !rule.exe.ends_with(".exe") || rule.exe.len() <= 4 ||
                rule.exe.contains(['/', '\\', ':', '?', '*', '\0']) || !seen.insert(rule.exe.clone()) {
                return Err("app-rules.toml 中请填写唯一的 exe 文件名".into());
            }
            if rule.hold_ms.is_some_and(|ms| !(100..=3000).contains(&ms))
                || rule.move_tolerance.is_some_and(|px| !(0..=100).contains(&px)) {
                return Err("app-rules.toml 的按压时长或移动容差超出范围".into());
            }
        }
        Ok(rules)
    }

    pub fn for_app(&self, exe: &str) -> AppRule {
        self.app.iter().find(|rule| rule.exe == exe).cloned().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_rules_do_not_accept_permission_grants() {
        let rules = AppRules::parse("[[app]]\nexe='Sample.EXE'\nno_copy=true\nhold_ms=350").unwrap();
        assert!(rules.for_app("sample.exe").no_copy);
        assert_eq!(rules.for_app("other.exe"), AppRule::default());
        for bad in [
            "[[app]]\nexe='*'", "[[app]]\nexe='code.exe'\nallow_ctrl_c=true",
            "[[app]]\nexe='code.exe'\n[[app]]\nexe='CODE.EXE'",
            "[[app]]\nexe='foo.exe'\nmove_tolerance=101"
        ] {
            assert!(AppRules::parse(bad).is_err());
        }
    }

    #[test]
    fn parses_common_bindings() {
        assert_eq!(parse("Alt+Space"), Ok(Some(Hotkey { modifiers: MOD_ALT, vk: 0x20 })));
        assert_eq!(
            parse(" ctrl + ALT + space "),
            Ok(Some(Hotkey { modifiers: MOD_CTRL | MOD_ALT, vk: 0x20 }))
        );
        assert_eq!(
            parse("Win+Shift+A"),
            Ok(Some(Hotkey { modifiers: MOD_WIN | MOD_SHIFT, vk: 'A' as u32 }))
        );
        assert_eq!(parse("Ctrl+`"), Ok(Some(Hotkey { modifiers: MOD_CTRL, vk: 0xC0 })));
        assert_eq!(parse("F8"), Ok(Some(Hotkey { modifiers: 0, vk: 0x77 })));
        assert_eq!(parse("Ctrl+F24"), Ok(Some(Hotkey { modifiers: MOD_CTRL, vk: 0x87 })));
    }

    #[test]
    fn empty_disables() {
        assert_eq!(parse(""), Ok(None));
        assert_eq!(parse("   "), Ok(None));
    }

    #[test]
    fn rejects_bad_bindings() {
        assert!(parse("Alt+Nope").is_err());
        assert!(parse("Alt+").is_err());
        assert!(parse("Alt").is_err());
        assert!(parse("Ctrl+A+B").is_err());
        assert!(parse("F25").is_err());
        // A bare letter would swallow ordinary typing.
        assert!(parse("A").is_err());
        assert!(parse("Shift+A").is_err());
        assert!(parse("Ctrl+C").is_err());
        assert!(parse("Ctrl+Insert").is_err());
        assert!(parse("Ctrl+Shift+C").is_err());
    }
}
