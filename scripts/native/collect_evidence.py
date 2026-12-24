#!/usr/bin/env python3
"""Generate, validate and summarise the six-target native acceptance records.

Reads the template fields from docs/11-slint-acceptance.csv (single source of
truth for column names and the six target rows) and works with per-target JSON
evidence records:

  {
    "schema": "jokershell-native-acceptance/v1",
    "rust_target": "x86_64-pc-windows-msvc",
    "fields": { "<every CSV column>": "..." },
    "verification": [
      {"id": "build-startup", "item": "...", "status": "未测|通过|失败|阻塞|不适用",
       "evidence": "...", "note": "..."}
    ]
  }

Hard rule: a record with 结论=通过 is rejected unless every required CSV field is
filled (no empty/placeholder values), the verification list is non-empty, every
verification item is 通过 (with evidence) or 不适用 (with a reason), and test +
product signatures are present. Items marked 通过 without evidence are rejected
even in records whose conclusion is still 待验收.

Commands:
  python scripts/native/collect_evidence.py list
  python scripts/native/collect_evidence.py init    --out-dir evidence/native
  python scripts/native/collect_evidence.py validate --dir evidence/native [--require-all-six]
  python scripts/native/collect_evidence.py summary --dir evidence/native --format md|json|both [--out PATH]
"""
from __future__ import annotations

import argparse
import csv
import json
import sys
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

sys.path.insert(0, str(Path(__file__).resolve().parent))

from common import TARGETS, TARGET_ORDER, NativeError, utc_now  # noqa: E402

DEFAULT_CSV = Path(__file__).resolve().parents[2] / "docs" / "11-slint-acceptance.csv"
EVIDENCE_SCHEMA = "jokershell-native-acceptance/v1"
SUMMARY_SCHEMA = "jokershell-native-evidence-summary/v1"

CONCLUSIONS = ("待验收", "通过", "失败", "阻塞", "不适用")
VERIFY_STATUSES = ("未测", "通过", "失败", "阻塞", "不适用")
UNFILLED_MARKERS = {
    "",
    "-",
    "--",
    "—",
    "待填",
    "待验收",
    "待测",
    "未测",
    "TBD",
    "TODO",
    "N/A",
    "NA",
    "NONE",
}
# Fields that must carry real values before a record may say 结论=通过.
REQUIRED_PASS_FIELDS = (
    "里程碑",
    "平台",
    "Rust目标",
    "平台负责人",
    "基线包",
    "候选提交与锁文件",
    "系统与设备",
    "显示环境",
    "渲染器",
    "双版本构建与启动",
    "本轮功能",
    "视觉对照",
    "输入与终端",
    "性能原始记录",
    "安装升级与回退",
    "证据链接",
    "测试签字",
    "产品签字",
)

PLATFORM_MATRIX_ITEMS = {
    "windows": "无 WebView2 环境启动、ConPTY、微软拼音、混合 DPI、托盘、文件剪贴板、自选目录、原生 ARM64",
    "macos": "Unix PTY、系统拼音、Command 与 Ctrl 分工、菜单、Dock、Retina、粘贴板、签名公证、Gatekeeper",
    "linux": "Unix PTY、X11 与原生 Wayland、IBus/Fcitx5、字体回退、分数缩放、文件选择与剪贴板、无托盘桌面、无 WebKitGTK 环境启动",
}


def is_unfilled(value: Any) -> bool:
    if not isinstance(value, str):
        return True
    text = value.strip()
    if not text:
        return True
    upper = text.upper()
    if text in UNFILLED_MARKERS or upper in UNFILLED_MARKERS:
        return True
    if upper.startswith("TBD") or upper.startswith("TODO"):
        return True
    if text.startswith("待填"):
        return True
    return False


def _write_json(path: Path, payload: Any) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w", encoding="utf-8", newline="\n") as handle:
        json.dump(payload, handle, ensure_ascii=False, indent=2)
        handle.write("\n")


def load_template(csv_path: Path) -> Tuple[List[str], Dict[str, Dict[str, str]]]:
    if not csv_path.is_file():
        raise NativeError(f"acceptance template CSV not found: {csv_path}")
    with csv_path.open("r", encoding="utf-8-sig", newline="") as handle:
        reader = csv.DictReader(handle)
        raw_fields = reader.fieldnames or []
        fieldnames = [name.strip() for name in raw_fields if name is not None]
        rows: Dict[str, Dict[str, str]] = {}
        for raw in reader:
            cleaned: Dict[str, str] = {}
            for key, value in raw.items():
                if key is None:
                    continue
                cleaned[key.strip()] = (value or "").strip()
            if not any(cleaned.values()):
                continue
            target = cleaned.get("Rust目标", "")
            if target not in TARGETS:
                raise NativeError(
                    f"{csv_path}: row Rust目标 {target!r} is not one of the six known targets"
                )
            rows[target] = cleaned
    if not fieldnames:
        raise NativeError(f"{csv_path}: no CSV header row found")
    for required in REQUIRED_PASS_FIELDS + ("差异或阻塞原因", "修复负责人", "复测日期", "结论"):
        if required not in fieldnames:
            raise NativeError(f"{csv_path}: template header is missing required column '{required}'")
    missing = [triple for triple in TARGET_ORDER if triple not in rows]
    if missing:
        raise NativeError(f"{csv_path}: template is missing target row(s): {', '.join(missing)}")
    for triple in TARGET_ORDER:
        row = rows[triple]
        if row.get("平台") != _platform_label(triple):
            raise NativeError(
                f"{csv_path}: row {triple} has platform {row.get('平台')!r}, expected {_platform_label(triple)!r}"
            )
    return fieldnames, rows


def _platform_label(triple: str) -> str:
    return {"windows": "Windows", "macos": "macOS", "linux": "Linux"}[TARGETS[triple].platform]


def default_verification_items(platform_name: str) -> List[Dict[str, str]]:
    platform_key = platform_name.lower()
    return [
        {
            "id": "build-startup",
            "item": "安装版与便携版 Release 构建、启动与版本标识",
            "status": "未测",
            "evidence": "",
            "note": "",
        },
        {
            "id": "platform-matrix",
            "item": PLATFORM_MATRIX_ITEMS.get(platform_key, "平台功能矩阵待补充"),
            "status": "未测",
            "evidence": "",
            "note": "",
        },
        {
            "id": "input-visual",
            "item": "输入与视觉对照（基准截图、DPI/缩放、输入法、终端交互）",
            "status": "未测",
            "evidence": "",
            "note": "",
        },
        {
            "id": "performance",
            "item": "性能与内存原始记录（同机对照、可复现命令与原始输出）",
            "status": "未测",
            "evidence": "",
            "note": "",
        },
        {
            "id": "install-upgrade-rollback",
            "item": "安装、便携、旧版升级、离线恢复与回退演练",
            "status": "未测",
            "evidence": "",
            "note": "",
        },
        {
            "id": "stability",
            "item": "稳定性（8 小时混合会话或阶段性长时间运行）",
            "status": "未测",
            "evidence": "",
            "note": "",
        },
    ]


def make_record(
    target: str,
    template_row: Dict[str, str],
    fieldnames: Sequence[str],
) -> Dict[str, Any]:
    fields = {name: template_row.get(name, "") for name in fieldnames}
    fields["平台"] = template_row.get("平台") or _platform_label(target)
    fields["Rust目标"] = target
    if is_unfilled(fields.get("结论", "")):
        fields["结论"] = "待验收"
    return {
        "schema": EVIDENCE_SCHEMA,
        "rust_target": target,
        "fields": fields,
        "verification": default_verification_items(TARGETS[target].platform),
    }


def _verification_counts(verification: Any) -> Dict[str, int]:
    counts = {status: 0 for status in VERIFY_STATUSES}
    if isinstance(verification, list):
        for item in verification:
            if isinstance(item, dict):
                status = item.get("status")
                if status in counts:
                    counts[status] += 1
    counts["total"] = sum(counts[status] for status in VERIFY_STATUSES)
    return counts


def validate_record(
    record: Any,
    fieldnames: Sequence[str],
    template_rows: Dict[str, Dict[str, str]],
) -> List[str]:
    violations: List[str] = []
    if not isinstance(record, dict):
        return ["record must be a JSON object"]
    if record.get("schema") != EVIDENCE_SCHEMA:
        violations.append(
            f"schema must be {EVIDENCE_SCHEMA!r}, got {record.get('schema')!r}"
        )
    target = record.get("rust_target")
    if not isinstance(target, str) or target not in TARGETS:
        violations.append(f"rust_target must be one of the six targets, got {target!r}")
        return violations

    template_row = template_rows.get(target, {})
    fields = record.get("fields")
    if not isinstance(fields, dict):
        violations.append("fields must be an object mapping every CSV column to a string")
        fields = {}

    allowed = set(fieldnames)
    for key in fields:
        if key not in allowed:
            violations.append(f"fields contains unknown column {key!r} not in acceptance CSV")
    for column in fieldnames:
        if column not in fields:
            violations.append(f"fields is missing template column {column!r}")
        elif not isinstance(fields[column], str):
            violations.append(f"fields[{column!r}] must be a string")
    if fields.get("Rust目标") != target:
        violations.append(
            f"fields['Rust目标']={fields.get('Rust目标')!r} does not match rust_target={target!r}"
        )
    expected_platform = template_row.get("平台") or _platform_label(target)
    if fields.get("平台") != expected_platform:
        violations.append(
            f"fields['平台']={fields.get('平台')!r} does not match template platform {expected_platform!r}"
        )

    verification = record.get("verification", [])
    if verification is None:
        verification = []
    if not isinstance(verification, list):
        violations.append("verification must be a list of objects")
        verification = []

    seen_ids = set()
    for index, item in enumerate(verification):
        if not isinstance(item, dict):
            violations.append(f"verification[{index}] must be an object")
            continue
        vid = item.get("id")
        if not isinstance(vid, str) or not vid.strip():
            violations.append(f"verification[{index}] is missing a non-empty id")
            vid = f"#{index + 1}"
        elif vid in seen_ids:
            violations.append(f"duplicate verification id {vid!r}")
        seen_ids.add(vid)
        for key in ("item", "status"):
            if not isinstance(item.get(key), str) or not item.get(key, "").strip():
                violations.append(f"verification item {vid} is missing a non-empty {key!r}")
        status = item.get("status")
        if status not in VERIFY_STATUSES:
            violations.append(
                f"verification item {vid} has invalid status {status!r}; expected one of {VERIFY_STATUSES}"
            )
            continue
        evidence = item.get("evidence", "")
        note = item.get("note", "")
        if not isinstance(evidence, str) or not isinstance(note, str):
            violations.append(f"verification item {vid} evidence/note must be strings")
            evidence = evidence if isinstance(evidence, str) else ""
            note = note if isinstance(note, str) else ""
        if status == "通过" and is_unfilled(evidence):
            violations.append(
                f"verification item {vid} is marked 通过 without evidence (未测项不得写成通过)"
            )
        if status == "不适用" and is_unfilled(note):
            violations.append(f"verification item {vid} is marked 不适用 without a reason in note")
        if status in ("失败", "阻塞") and is_unfilled(note) and is_unfilled(evidence):
            violations.append(
                f"verification item {vid} is marked {status} without note or evidence"
            )

    conclusion = fields.get("结论", "")
    conclusion = conclusion.strip() if isinstance(conclusion, str) else ""
    if conclusion not in CONCLUSIONS:
        violations.append(
            f"结论 must be one of {CONCLUSIONS}, got {conclusion!r}"
        )
    elif conclusion == "通过":
        for column in REQUIRED_PASS_FIELDS:
            value = fields.get(column, "")
            if is_unfilled(value):
                violations.append(
                    f"结论=通过 but required field '{column}' is empty or placeholder ({value!r})"
                )
        if not verification:
            violations.append("结论=通过 requires a non-empty verification list")
        for index, item in enumerate(verification):
            if not isinstance(item, dict):
                continue
            vid = item.get("id") or f"#{index + 1}"
            status = item.get("status")
            if status not in VERIFY_STATUSES:
                violations.append(f"结论=通过 but verification item {vid} has invalid status {status!r}")
            elif status in ("未测", "失败", "阻塞"):
                violations.append(
                    f"结论=通过 but verification item {vid} status is {status!r} "
                    "(must be 通过 with evidence or 不适用 with reason)"
                )
            elif status == "通过" and is_unfilled(item.get("evidence", "")):
                violations.append(f"结论=通过 but verification item {vid} has no evidence")
            elif status == "不适用" and is_unfilled(item.get("note", "")):
                violations.append(f"结论=通过 but verification item {vid} is 不适用 without reason")
    elif conclusion == "不适用":
        if is_unfilled(fields.get("差异或阻塞原因", "")):
            violations.append("结论=不适用 requires 差异或阻塞原因 to justify 不适用")
    elif conclusion in ("失败", "阻塞"):
        if is_unfilled(fields.get("差异或阻塞原因", "")):
            violations.append(f"结论={conclusion} requires 差异或阻塞原因")

    return violations


def _load_record(path: Path) -> Tuple[Optional[Any], Optional[str]]:
    try:
        return json.loads(path.read_text(encoding="utf-8-sig")), None
    except OSError as exc:
        return None, f"cannot read record: {exc}"
    except ValueError as exc:
        return None, f"invalid JSON: {exc}"


def _collect_record_paths(args: argparse.Namespace) -> List[Path]:
    paths: List[Path] = []
    if getattr(args, "dir", None):
        directory = Path(args.dir)
        if not directory.is_dir():
            raise NativeError(f"evidence directory not found: {directory}")
        paths.extend(sorted(directory.glob("*.json")))
    for item in getattr(args, "files", []) or []:
        paths.append(Path(item))
    if not paths:
        raise NativeError(
            "no evidence records given; pass --dir <dir> or one or more JSON record files"
        )
    return paths


def cmd_list(args: argparse.Namespace) -> int:
    _fieldnames, rows = load_template(Path(args.csv))
    print("rust_target\tplatform\tconclusion\tdisplay/verification note")
    for triple in TARGET_ORDER:
        row = rows[triple]
        note = row.get("显示环境", "") or row.get("系统与设备", "")
        print(f"{triple}\t{row.get('平台', '')}\t{row.get('结论', '')}\t{note}")
    return 0


def cmd_init(args: argparse.Namespace) -> int:
    fieldnames, rows = load_template(Path(args.csv))
    out_dir = Path(args.out_dir)
    planned = [out_dir / f"{triple}.json" for triple in TARGET_ORDER]
    existing = [path for path in planned if path.exists()]
    if existing and not args.force:
        raise NativeError(
            "refusing to overwrite existing evidence records: "
            + ", ".join(str(path) for path in existing)
            + " (pass --force to replace them)"
        )
    out_dir.mkdir(parents=True, exist_ok=True)
    for triple, path in zip(TARGET_ORDER, planned):
        record = make_record(triple, rows[triple], fieldnames)
        _write_json(path, record)
        print(f"[OK] wrote {path}")
    print(
        "NOTE: generated records are 待验收 with 未测 verification items. "
        "Do not change 结论 to 通过 until every required field and verification item has real evidence."
    )
    return 0


def cmd_validate(args: argparse.Namespace) -> int:
    fieldnames, rows = load_template(Path(args.csv))
    paths = _collect_record_paths(args)
    violations_total = 0
    seen_targets = set()
    for path in paths:
        record, error = _load_record(path)
        if error is not None:
            print(f"[FAIL] {path}: {error}")
            violations_total += 1
            continue
        target = record.get("rust_target") if isinstance(record, dict) else str(path)
        violations = validate_record(record, fieldnames, rows)
        conclusion = ""
        if isinstance(record, dict) and isinstance(record.get("fields"), dict):
            conclusion = str(record["fields"].get("结论", ""))
        if isinstance(target, str) and target in TARGETS:
            seen_targets.add(target)
        if violations:
            violations_total += len(violations)
            print(f"[FAIL] {target}: conclusion={conclusion or '?'} ({len(violations)} violation(s))")
            for item in violations:
                print(f"  - {item}")
        else:
            print(f"[OK] {target}: conclusion={conclusion or '?'} (schema/fields/verification valid)")
    missing = [triple for triple in TARGET_ORDER if triple not in seen_targets]
    if missing:
        message = "missing records for target(s): " + ", ".join(missing)
        if args.require_all_six:
            print(f"[FAIL] {message}")
            violations_total += len(missing)
        else:
            print(f"[INFO] {message}")
    if violations_total:
        print(f"RESULT: FAIL ({violations_total} violation(s))")
        return 1
    print(f"RESULT: PASS ({len(paths)} record(s) validated)")
    return 0


def _counts_of(records: List[Dict[str, Any]]) -> Dict[str, int]:
    counts = {
        "records_present": len(records),
        "records_valid": 0,
        "records_with_violations": 0,
        "passed": 0,
        "failed": 0,
        "blocked": 0,
        "pending": 0,
        "not_applicable": 0,
        "invalid_conclusion": 0,
        "verification_total": 0,
        "verification_passed": 0,
        "verification_untested": 0,
        "verification_failed": 0,
        "verification_blocked": 0,
        "verification_not_applicable": 0,
    }
    mapping = {
        "通过": "passed",
        "失败": "failed",
        "阻塞": "blocked",
        "待验收": "pending",
        "不适用": "not_applicable",
    }
    for record in records:
        if record["valid"]:
            counts["records_valid"] += 1
        else:
            counts["records_with_violations"] += 1
        conclusion = record.get("conclusion", "")
        key = mapping.get(conclusion)
        if key:
            counts[key] += 1
        else:
            counts["invalid_conclusion"] += 1
        verification = record["verification_counts"]
        for status in VERIFY_STATUSES:
            counts["verification_total"] += verification[status]
        counts["verification_passed"] += verification["通过"]
        counts["verification_untested"] += verification["未测"]
        counts["verification_failed"] += verification["失败"]
        counts["verification_blocked"] += verification["阻塞"]
        counts["verification_not_applicable"] += verification["不适用"]
    return counts


def _md_cell(value: Any) -> str:
    text = "" if value is None else str(value)
    text = text.replace("\r", " ").replace("\n", " ").replace("|", "\\|").strip()
    return text or "-"


def build_summary(args: argparse.Namespace) -> Tuple[Dict[str, Any], str, bool]:
    fieldnames, rows = load_template(Path(args.csv))
    directory = Path(args.dir)
    if not directory.is_dir():
        raise NativeError(f"evidence directory not found: {directory}")
    paths = sorted(directory.glob("*.json"))

    records: List[Dict[str, Any]] = []
    seen_targets = set()
    all_violations: List[str] = []
    for path in paths:
        record, error = _load_record(path)
        if error is not None:
            all_violations.append(f"{path.name}: {error}")
            records.append(
                {
                    "rust_target": path.stem,
                    "platform": "",
                    "conclusion": "",
                    "valid": False,
                    "violations": [error],
                    "verification_counts": _verification_counts([]),
                    "fields": {},
                }
            )
            continue
        if not isinstance(record, dict):
            all_violations.append(f"{path.name}: record must be a JSON object")
            continue
        target = record.get("rust_target", path.stem)
        violations = validate_record(record, fieldnames, rows)
        fields = record.get("fields") if isinstance(record.get("fields"), dict) else {}
        conclusion = fields.get("结论", "") if isinstance(fields.get("结论"), str) else ""
        verification_counts = _verification_counts(record.get("verification"))
        if isinstance(target, str) and target in TARGETS:
            seen_targets.add(target)
        entry = {
            "rust_target": target,
            "platform": fields.get("平台", ""),
            "conclusion": conclusion,
            "valid": len(violations) == 0,
            "violations": violations,
            "verification_counts": verification_counts,
            "fields": {
                "里程碑": fields.get("里程碑", ""),
                "平台负责人": fields.get("平台负责人", ""),
                "差异或阻塞原因": fields.get("差异或阻塞原因", ""),
                "证据链接": fields.get("证据链接", ""),
                "测试签字": fields.get("测试签字", ""),
                "产品签字": fields.get("产品签字", ""),
            },
        }
        records.append(entry)
        for item in violations:
            all_violations.append(f"{target}: {item}")

    missing = [triple for triple in TARGET_ORDER if triple not in seen_targets]
    ordered = sorted(
        records,
        key=lambda item: TARGET_ORDER.index(item["rust_target"])
        if item["rust_target"] in TARGET_ORDER
        else len(TARGET_ORDER),
    )
    counts = _counts_of(records)
    counts["missing_targets"] = len(missing)
    counts["records_expected"] = len(TARGET_ORDER)
    summary: Dict[str, Any] = {
        "schema": SUMMARY_SCHEMA,
        "generated_at": utc_now(),
        "template_csv": str(args.csv),
        "counts": counts,
        "missing_targets": missing,
        "records": ordered,
        "violations": all_violations,
        "note": (
            "Only records with 结论=通过 and zero validation violations count as passed. "
            "Untested items, placeholders and missing signatures are never counted as passed."
        ),
    }

    lines: List[str] = []
    lines.append("# JokerShell 原生迁移验收摘要")
    lines.append("")
    lines.append(f"- 生成时间：{summary['generated_at']}")
    lines.append(f"- 模板：`{args.csv}`")
    lines.append(
        f"- 记录：{counts['records_present']}/{len(TARGET_ORDER)}（有效 {counts['records_valid']}，"
        f"违规 {counts['records_with_violations']}，缺失 {len(missing)}）"
    )
    lines.append(
        f"- 结论：通过 {counts['passed']}，失败 {counts['failed']}，阻塞 {counts['blocked']}，"
        f"待验收 {counts['pending']}，不适用 {counts['not_applicable']}，无效结论 {counts['invalid_conclusion']}"
    )
    lines.append("")
    lines.append("| 平台 | Rust 目标 | 结论 | 验证项（通过/总） | 记录校验 | 差异或阻塞原因 |")
    lines.append("|---|---|---|---|---|---|")
    by_target = {entry["rust_target"]: entry for entry in ordered}
    for triple in TARGET_ORDER:
        entry = by_target.get(triple)
        if entry is None:
            lines.append(
                f"| {_md_cell(_platform_label(triple))} | `{triple}` | 缺失 | 0/0 | 缺失 | 未提交记录（不得视为通过） |"
            )
            continue
        verification = entry["verification_counts"]
        valid_text = "通过" if entry["valid"] else f"违规 {len(entry['violations'])}"
        reason = entry["fields"].get("差异或阻塞原因", "")
        if is_unfilled(reason):
            reason = "-"
        lines.append(
            "| "
            + " | ".join(
                [
                    _md_cell(entry["platform"] or _platform_label(triple)),
                    f"`{triple}`",
                    _md_cell(entry["conclusion"]),
                    f"{verification['通过']}/{verification['total']}",
                    valid_text,
                    _md_cell(reason),
                ]
            )
            + " |"
        )
    lines.append("")
    if all_violations:
        lines.append("## 违规项")
        lines.append("")
        for violation in all_violations:
            lines.append(f"- {_md_cell(violation)}")
        lines.append("")
    else:
        lines.append("## 违规项")
        lines.append("")
        lines.append("- 无（注意：待验收/未测项不算通过）")
        lines.append("")
    lines.append("> 说明：只有 `结论=通过` 且记录校验无违规（必填字段、证据链接、测试/产品签字齐全，验证项均有证据或已说明不适用）才计为通过；未测项不得记为通过。")
    markdown = "\n".join(lines) + "\n"
    failed = bool(all_violations) or (args.require_all_six and bool(missing))
    return summary, markdown, failed


def cmd_summary(args: argparse.Namespace) -> int:
    summary, markdown, failed = build_summary(args)
    if args.format == "md":
        sys.stdout.write(markdown)
        if args.out:
            out = Path(args.out)
            out.parent.mkdir(parents=True, exist_ok=True)
            out.write_text(markdown, encoding="utf-8", newline="\n")
    elif args.format == "json":
        text = json.dumps(summary, ensure_ascii=False, indent=2) + "\n"
        sys.stdout.write(text)
        if args.out:
            out = Path(args.out)
            out.parent.mkdir(parents=True, exist_ok=True)
            out.write_text(text, encoding="utf-8", newline="\n")
    else:  # both
        if not args.out:
            raise NativeError("--format both requires --out DIR (writes summary.json and summary.md)")
        out_dir = Path(args.out)
        out_dir.mkdir(parents=True, exist_ok=True)
        (out_dir / "summary.json").write_text(
            json.dumps(summary, ensure_ascii=False, indent=2) + "\n",
            encoding="utf-8",
            newline="\n",
        )
        (out_dir / "summary.md").write_text(markdown, encoding="utf-8", newline="\n")
        sys.stdout.write(markdown)
        print(f"[OK] wrote {out_dir / 'summary.json'} and {out_dir / 'summary.md'}")
    if failed:
        print("RESULT: FAIL (evidence has validation violations or missing required targets)", file=sys.stderr)
        return 1
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Generate/validate/summarise six-target JokerShell native acceptance records"
    )
    sub = parser.add_subparsers(dest="command", required=True)

    p = sub.add_parser("list", help="list the six template rows from docs/11-slint-acceptance.csv")
    p.add_argument("--csv", default=str(DEFAULT_CSV))
    p.set_defaults(func=cmd_list)

    p = sub.add_parser("init", help="create six skeleton evidence JSON records (default 待验收/未测)")
    p.add_argument("--out-dir", required=True)
    p.add_argument("--csv", default=str(DEFAULT_CSV))
    p.add_argument("--force", action="store_true", help="overwrite existing records")
    p.set_defaults(func=cmd_init)

    p = sub.add_parser("validate", help="validate evidence JSON record(s)")
    p.add_argument("files", nargs="*", help="record JSON files")
    p.add_argument("--dir", default=None, help="directory of *.json records")
    p.add_argument("--csv", default=str(DEFAULT_CSV))
    p.add_argument("--require-all-six", action="store_true")
    p.set_defaults(func=cmd_validate)

    p = sub.add_parser("summary", help="produce Markdown/JSON summary of records in a directory")
    p.add_argument("--dir", required=True)
    p.add_argument("--csv", default=str(DEFAULT_CSV))
    p.add_argument("--format", choices=["md", "json", "both"], default="md")
    p.add_argument("--out", default=None, help="output file (md/json) or directory (both)")
    p.add_argument("--require-all-six", action="store_true")
    p.set_defaults(func=cmd_summary)
    return parser


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        return int(args.func(args))
    except NativeError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
