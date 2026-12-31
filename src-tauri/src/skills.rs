//! 内置静态技能数据表（编译期嵌入 `data/skills_table.json`，零外置文件依赖）。
//!
//! 提供：
//! 1. `lookup_name(skill_id)`：技能中文名；
//! 2. `lookup_c_skill(skill_id, skill_lv)`：技能固定伤害等效稀释项 `C_skill = fixed[lv-1] / rate`
//!    代入攻击力乘区 `M = A * R + Refine + Element + C_skill`。

use serde::Deserialize;
use std::collections::HashMap;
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
        })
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
        assert!(raw.len() > 100, "内置技能表条目异常偏少: {}", raw.len());
        let named = raw.values().filter(|m| !m.name.is_empty()).count();
        assert!(named > 100, "内置技能表有效中文技能名数量异常偏少: {named}");
        assert_eq!(SkillMetaTable::global().len(), raw.len());
    }
}
