"""
从 PotRooms/StarResonanceData 的 ztable JSON 中提取精简内置技能静态表：
  src-tauri/data/skills_table.json

每个 skill_id (TypeEnum) 条目包含：
  name:   技能中文名（优先 DamageAttrTable.Name / SkillTable.NameDesign / SkillTable.Name）
  rate:   满阶（6阶突破）倍率（PVEDamageRadio[-1] / 10000.0，例如 1.4 表示 140%）
  fixed:  逐级固定伤害数组（PVEFixedParameter，索引 lv-1；为空表示无固定伤害 C_skill=0）
  c30:    Lv.30 时的等效稀释项 fixed[-1] / rate（便于快速查阅）
"""

from __future__ import annotations

import json
import os
from typing import Any, Dict, List

ROOT_DIR = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
RAW_DIR = os.path.join(ROOT_DIR, "data", "raw")
OUT_PATH = os.path.join(ROOT_DIR, "src-tauri", "data", "skills_table.json")


def main() -> None:
    with open(os.path.join(RAW_DIR, "DamageAttrTable.json"), "r", encoding="utf-8") as f:
        dmg_tbl: Dict[str, Any] = json.load(f)
    with open(os.path.join(RAW_DIR, "SkillTable.json"), "r", encoding="utf-8") as f:
        sk_tbl: Dict[str, Any] = json.load(f)

    # 收集每个 TypeEnum 下包含有效 PVEDamageRadio 的代表条目
    by_skill: Dict[str, Dict[str, Any]] = {}
    for _, row in dmg_tbl.items():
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
        dmg_name = (row.get("Name") or "").strip()
        sk_row = sk_tbl.get(key) or {}
        sk_name = (sk_row.get("NameDesign") or sk_row.get("Name") or "").strip()
        name = sk_name or dmg_name

        cur = by_skill.get(key)
        # 优先选择有 fixed 数组且 length 更完整、有名字的条目
        score = (1 if fixed else 0, len(fixed), 1 if name else 0)
        if cur is None or score > cur["_score"]:
            c30 = round(fixed[-1] / base_rate, 2) if fixed else 0.0
            by_skill[key] = {
                "name": name,
                "rate": round(base_rate, 4),
                "fixed": fixed,
                "c30": c30,
                "_score": score,
            }

    # 补充 SkillTable 中纯名称但不在 DamageAttrTable 中的条目
    for key, sk_row in sk_tbl.items():
        if key not in by_skill:
            name = (sk_row.get("NameDesign") or sk_row.get("Name") or "").strip()
            if name:
                by_skill[key] = {
                    "name": name,
                    "rate": 0.0,
                    "fixed": [],
                    "c30": 0.0,
                    "_score": (0, 0, 1),
                }

    # 移除内部评分字段
    out: Dict[str, Any] = {}
    for k in sorted(by_skill.keys(), key=lambda x: int(x) if x.isdigit() else 0):
        v = by_skill[k]
        out[k] = {
            "name": v["name"],
            "rate": v["rate"],
            "fixed": v["fixed"],
        }

    os.makedirs(os.path.dirname(OUT_PATH), exist_ok=True)
    with open(OUT_PATH, "w", encoding="utf-8") as f:
        json.dump(out, f, ensure_ascii=False, separators=(",", ":"))

    size_kb = os.path.getsize(OUT_PATH) / 1024.0
    print(f"生成成功: {OUT_PATH} ({size_kb:.1f} KB, 共 {len(out)} 条技能)")
    for check_id in ["240101", "2401", "2410", "2412", "2413", "2206401", "2301", "55342"]:
        item = out.get(check_id)
        if item:
            rate = item["rate"]
            fx = item["fixed"]
            c30 = round(fx[-1] / rate, 2) if (fx and rate > 0) else 0.0
            print(f"  [{check_id}] name={item['name']!r} rate={rate} fixed_lv30={fx[-1] if fx else 0} c30={c30}")


if __name__ == "__main__":
    main()
