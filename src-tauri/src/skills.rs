// SPDX-License-Identifier: AGPL-3.0-only
//! 内置静态技能数据表（编译期嵌入 `data/skills_table.json`，零外置文件依赖），
//! 并支持启动时从 exe 同级目录 / 当前工作目录热加载外置 `skill_names.json` 覆盖或新增技能名。
//!
//! 提供：
//! 1. `lookup_name(skill_id)`：技能中文名；
//! 2. `lookup_c_skill(skill_id, skill_lv)`：技能固定伤害等效稀释项 `C_skill = fixed[lv-1] / rate`
//!    代入攻击力乘区 `M = A * R + Refine + Element + C_skill`。

use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

const SKILLS_JSON: &str = include_str!("../data/skills_table.json");

#[derive(Debug, Clone, Deserialize)]
pub struct SkillMeta {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub rate: f64,
    #[serde(default)]
    pub fixed: Vec<f64>,
}

pub struct SkillMetaTable {
    map: HashMap<u64, SkillMeta>,
}

impl SkillMetaTable {
    pub fn global() -> &'static SkillMetaTable {
        static INSTANCE: OnceLock<SkillMetaTable> = OnceLock::new();
        INSTANCE.get_or_init(|| {
            let mut tbl = Self::from_embedded_json();
            tbl.load_external_overrides();
            tbl
        })
    }

    fn from_embedded_json() -> Self {
        let raw: HashMap<String, SkillMeta> = match serde_json::from_str(SKILLS_JSON) {
            Ok(parsed) => parsed,
            Err(err) => {
                eprintln!("[MangoDPS] 静态技能表 skills_table.json 解析失败，已降级为空表: {err}");
                HashMap::new()
            }
        };
        let mut map = HashMap::with_capacity(raw.len());
        for (k, v) in raw {
            if let Ok(id) = k.parse::<u64>() {
                map.insert(id, v);
            }
        }
        SkillMetaTable { map }
    }

    /// 从 JSON 字符串应用外置技能名覆盖（仅修改/新增 `name`，完整保留既有 `rate`/`fixed`）。
    /// 自动跳过非数字键（如 `"license"` 等元数据）。
    pub fn apply_override_json(&mut self, json_str: &str) -> Result<usize, String> {
        let root: Value =
            serde_json::from_str(json_str).map_err(|err| format!("JSON 解析失败: {err}"))?;
        let obj = root
            .as_object()
            .ok_or_else(|| "顶层必须为 JSON 对象".to_string())?;

        let mut applied = 0usize;
        for (k, v) in obj {
            let Ok(id) = k.parse::<u64>() else {
                continue;
            };
            let maybe_name = match v {
                Value::String(s) => Some(s.trim()),
                Value::Object(entry) => entry.get("name").and_then(|n| n.as_str()).map(str::trim),
                _ => None,
            };
            let Some(name) = maybe_name.filter(|s| !s.is_empty()) else {
                continue;
            };
            if let Some(existing) = self.map.get_mut(&id) {
                existing.name = name.to_string();
            } else {
                self.map.insert(
                    id,
                    SkillMeta {
                        name: name.to_string(),
                        rate: 0.0,
                        fixed: Vec::new(),
                    },
                );
            }
            applied += 1;
        }
        Ok(applied)
    }

    /// 依次探测 exe 同级目录与当前工作目录下的 `skill_names.json`（去重）并热加载。
    pub fn load_external_overrides(&mut self) {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(p) = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("skill_names.json")))
        {
            candidates.push(p);
        }
        if let Some(p) = std::env::current_dir().ok().map(|d| d.join("skill_names.json")) {
            if !candidates.contains(&p) {
                candidates.push(p);
            }
        }

        for path in candidates {
            if !path.is_file() {
                continue;
            }
            let content = match std::fs::read_to_string(&path) {
                Ok(c) => c,
                Err(err) => {
                    eprintln!(
                        "[MangoDPS] 读取外置技能名覆盖文件失败 ({}): {err}",
                        path.display()
                    );
                    continue;
                }
            };
            match self.apply_override_json(&content) {
                Ok(n) => {
                    eprintln!(
                        "[MangoDPS] 已加载外置技能名覆盖 ({}): {n} 条",
                        path.display()
                    );
                }
                Err(err) => {
                    eprintln!(
                        "[MangoDPS] 解析外置技能名覆盖文件失败 ({}): {err}",
                        path.display()
                    );
                }
            }
        }
    }

    pub fn get(&self, skill_id: u64) -> Option<&SkillMeta> {
        self.map.get(&skill_id)
    }

    pub fn lookup_name(&self, skill_id: u64) -> String {
        self.map
            .get(&skill_id)
            .filter(|m| !m.name.is_empty())
            .map(|m| m.name.clone())
            .unwrap_or_else(|| format!("技能 #{skill_id}"))
    }

    /// 返回给定 `(skill_id, skill_lv)` 的固定伤害等效稀释项 `C_skill = fixed[lv-1] / rate`。
    /// 未知技能或无固定伤害部分时安全返回 `0.0`。
    pub fn lookup_c_skill(&self, skill_id: u64, skill_lv: u64) -> f64 {
        let Some(meta) = self.map.get(&skill_id) else {
            return 0.0;
        };
        if meta.rate <= 0.0 || meta.fixed.is_empty() {
            return 0.0;
        }
        let idx = if skill_lv == 0 {
            meta.fixed.len() - 1
        } else {
            ((skill_lv as usize).saturating_sub(1)).min(meta.fixed.len() - 1)
        };
        let flat = meta.fixed[idx];
        if flat <= 0.0 {
            0.0
        } else {
            flat / meta.rate
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_embedded_skills_table_valid() {
        let raw: HashMap<String, SkillMeta> =
            serde_json::from_str(SKILLS_JSON).expect("内置 skills_table.json 必须为合法 JSON");
        assert!(raw.len() > 10000, "内置技能表条目异常偏少: {}", raw.len());
        let named = raw.values().filter(|m| !m.name.is_empty()).count();
        assert!(named > 10000, "内置技能表有效中文技能名数量异常偏少: {named}");
        assert!(SkillMetaTable::global().len() >= raw.len());
    }

    #[test]
    fn test_embedded_skills_table_in_game_cn_names() {
        let tbl = SkillMetaTable::from_embedded_json();
        let expected = [
            // 灵魂乐手
            (2301, "琴弦撩拨"),
            (2306, "增幅节拍"),
            (2312, "激涌五重奏"),
            (2313, "热情挥洒"),
            (55341, "鸣奏·英勇乐章"),
            (55342, "鸣奏·愈合乐章"),
            // 神盾骑士
            (2401, "公正之剑"),
            (2405, "英勇盾击"),
            (2407, "凛威·圣光灌注"),
            (2410, "裁决"),
            (2412, "清算"),
            (2413, "炽热清算"),
            (2450, "光明冲击"),
            (240101, "投掷盾牌"),
            (2206401, "神圣之击"),
            (2206460, "盾击守护"),
            // 冰法
            (1241, "寒冰射线"),
            // 新职业无相
            (1601, "炽热挥击"),
            (35107, "无相火斩"),
            // 幸运一击
            (2031110, "幸运一击"),
        ];
        for (id, want) in expected {
            assert_eq!(tbl.lookup_name(id), want, "skill_id={id} 名称不匹配");
        }
        assert!((tbl.lookup_c_skill(240101, 30) - 285.71).abs() < 0.1);
        assert!((tbl.lookup_c_skill(2410, 30) - 285.71).abs() < 0.1);
        assert!((tbl.lookup_c_skill(2301, 30) - 428.57).abs() < 0.1);
    }

    #[test]
    fn test_external_skill_override_preserves_math() {
        let mut tbl = SkillMetaTable::from_embedded_json();
        let before_c = tbl.lookup_c_skill(240101, 30);
        let override_json = r#"{
            "license": "AGPL-3.0",
            "240101": "自定义盾牌",
            "2301": { "name": "自定义琴弦" },
            "99999999": "测试新技能",
            "2401": "   "
        }"#;
        let applied = tbl
            .apply_override_json(override_json)
            .expect("合法覆盖 JSON 应成功");
        assert_eq!(applied, 3);
        assert_eq!(tbl.lookup_name(240101), "自定义盾牌");
        assert_eq!(tbl.lookup_name(2301), "自定义琴弦");
        assert_eq!(tbl.lookup_name(99999999), "测试新技能");
        assert_eq!(tbl.lookup_name(2401), "公正之剑");
        assert!((tbl.lookup_c_skill(240101, 30) - before_c).abs() < 1e-6);

        assert!(tbl.apply_override_json("[1,2,3]").is_err());
        assert!(tbl.apply_override_json("{broken").is_err());
    }
}
