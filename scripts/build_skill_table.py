"""
生成精简内置技能静态表：
  src-tauri/data/skills_table.json

数据源与名称优先级（从高到低）：
  1. dmlgzs/StarResonanceDamageCounter  tables/skill_names_new.json  (最新赛季全职业含无相/赤红 + 幻想校正)
  2. anying1073/StarResonanceDps        skills.zh-CN.json            (15,000+ 全量中文技能/Buff/子效果/治疗表)
  3. dmlgzs/StarResonanceDamageCounter  tables/skill_names.json      (补充老版本少量条目)
  4. 本地 PotRooms/StarResonanceData 的 DamageAttrTable.json / SkillTable.json（仅兜底，忽略 "场地标记01"）

数值保留原则：
  - 完整保留 DamageAttrTable.json 提取的全部 rate / fixed 数组，确保 rDPS C_skill 计算零退化。
  - 体积优化：仅当 rate > 0.0 或 fixed 非空时输出相应字段（Rust 端 SkillMeta 已启用 #[serde(default)]）。
"""

from __future__ import annotations

import json
import os
from typing import Any, Dict, List

ROOT_DIR = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
RAW_DIR = os.path.join(ROOT_DIR, "data", "raw")
OUT_PATH = os.path.join(ROOT_DIR, "src-tauri", "data", "skills_table.json")

PLACEHOLDER_NAMES = {"场地标记01"}


def load_json(path: str) -> Dict[str, Any]:
    with open(path, "r", encoding="utf-8") as f:
        data = json.load(f)
    if not isinstance(data, dict):
        raise ValueError(f"期望 JSON 对象: {path}")
    return data


def load_name_map(filename: str) -> Dict[str, str]:
    path = os.path.join(RAW_DIR, filename)
    raw = load_json(path)
    out: Dict[str, str] = {}
    for k, v in raw.items():
        if not isinstance(k, str) or not k.isdigit():
            continue
        name = ""
        if isinstance(v, str):
            name = v.strip()
        elif isinstance(v, dict):
            val = v.get("name")
            if isinstance(val, str):
                name = val.strip()
        if name and name not in PLACEHOLDER_NAMES:
            out[k] = name
    return out


def clean_fallback_name(val: Any) -> str:
    if not isinstance(val, str):
        return ""
    s = val.strip()
    if not s or s in PLACEHOLDER_NAMES:
        return ""
    return s


def main() -> None:
    dmg_tbl = load_json(os.path.join(RAW_DIR, "DamageAttrTable.json"))
    sk_tbl = load_json(os.path.join(RAW_DIR, "SkillTable.json"))

    # 社区中文名映射表（按优先级排列：高 -> 低）
    name_sources = [
        ("dmlgzs_skill_names_new.json", load_name_map("dmlgzs_skill_names_new.json")),
        ("anying_skills_zh_cn.json", load_name_map("anying_skills_zh_cn.json")),
        ("dmlgzs_skill_names.json", load_name_map("dmlgzs_skill_names.json")),
    ]
    for fname, mp in name_sources:
        print(f"已加载社区名称表 {fname}: {len(mp)} 条")

    def resolve_community_name(skill_id: str) -> str:
        for _, mp in name_sources:
            nm = mp.get(skill_id)
            if nm:
                return nm
        return ""

    # 1. 从 DamageAttrTable 提取每个 TypeEnum 下的最佳 rate / fixed
    by_skill: Dict[str, Dict[str, Any]] = {}
    for _, row in dmg_tbl.items():
        if not isinstance(row, dict):
            continue
        te = row.get("TypeEnum")
        if not te:
            continue
        key = str(te)
        ratios: List[int] = row.get("PVEDamageRadio") or []
        fixed: List[int] = row.get("PVEFixedParameter") or []
        if not ratios:
            continue
        base_rate = ratios[-1] / 10000.0
        if base_rate <= 0:
            continue

        dmg_name = clean_fallback_name(row.get("Name"))
        sk_row = sk_tbl.get(key) if isinstance(sk_tbl.get(key), dict) else {}
        sk_name = clean_fallback_name(sk_row.get("Name")) or clean_fallback_name(sk_row.get("NameDesign"))
        fallback_name = sk_name or dmg_name

        cur = by_skill.get(key)
        # 与旧版保持完全一致的优选规则，确保 rate / fixed 数值零退化
        orig_dmg_name = (row.get("Name") or "").strip()
        orig_sk_name = ((sk_row.get("NameDesign") or sk_row.get("Name") or "")).strip()
        orig_name = orig_sk_name or orig_dmg_name
        score = (1 if fixed else 0, len(fixed), 1 if orig_name else 0)
        if cur is None or score > cur["_score"]:
            by_skill[key] = {
                "fallback_name": fallback_name,
                "rate": round(base_rate, 4),
                "fixed": fixed,
                "_score": score,
            }

    # 2. 合并所有技能 ID 集合（DamageAttrTable + SkillTable + 3 份社区中文表）
    all_ids = set(by_skill.keys())
    for k in sk_tbl.keys():
        if isinstance(k, str) and k.isdigit():
            all_ids.add(k)
    for _, mp in name_sources:
        all_ids.update(mp.keys())

    # 3. 合成最终精简条目
    out: Dict[str, Any] = {}
    community_hit = 0
    for key in sorted(all_ids, key=lambda x: int(x)):
        math_entry = by_skill.get(key)
        rate = math_entry["rate"] if math_entry else 0.0
        fixed = math_entry["fixed"] if math_entry else []

        name = resolve_community_name(key)
        if name:
            community_hit += 1
        elif math_entry:
            name = math_entry["fallback_name"]
        else:
            sk_row = sk_tbl.get(key)
            if isinstance(sk_row, dict):
                name = clean_fallback_name(sk_row.get("Name")) or clean_fallback_name(sk_row.get("NameDesign"))

        # 跳过既无名称又无数值的空条目
        if not name and rate <= 0.0 and not fixed:
            continue

        entry: Dict[str, Any] = {"name": name}
        if rate > 0.0 or fixed:
            entry["rate"] = rate
        if fixed:
            entry["fixed"] = fixed
        out[key] = entry

    os.makedirs(os.path.dirname(OUT_PATH), exist_ok=True)
    with open(OUT_PATH, "w", encoding="utf-8") as f:
        json.dump(out, f, ensure_ascii=False, separators=(",", ":"))

    size_kb = os.path.getsize(OUT_PATH) / 1024.0
    print(f"生成成功: {OUT_PATH} ({size_kb:.1f} KB, 共 {len(out)} 条技能, 社区中文命中 {community_hit} 条)")

    check_ids = [
        "1241", "1601", "35107",
        "2301", "2306", "2312", "2313", "2314",
        "2401", "2405", "2407", "2410", "2412", "2413", "2450", "240101",
        "2206401", "2206460",
        "55341", "55342", "2031110",
    ]
    for cid in check_ids:
        item = out.get(cid)
        if item:
            rate = item.get("rate", 0.0)
            fx = item.get("fixed", [])
            c30 = round(fx[-1] / rate, 2) if (fx and rate > 0) else 0.0
            print(f"  [{cid:>7}] name={item['name']!r} rate={rate} fixed_lv30={fx[-1] if fx else 0} c30={c30}")
        else:
            print(f"  [{cid:>7}] <MISSING>")


if __name__ == "__main__":
    main()
