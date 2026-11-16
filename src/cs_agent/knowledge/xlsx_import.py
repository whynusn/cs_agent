"""Heuristic importer for the first non-standard Excel knowledge source."""

import hashlib
import re
from collections import Counter
from datetime import UTC, datetime
from typing import BinaryIO

import openpyxl

from cs_agent.schemas import KnowledgeUnit, SourceRef

_AMOUNT_PATTERN = re.compile(r"(?:\d+\s*[→到、/]\s*)+\d+|\d+(?:\.\d+)?\s*元")
_VARIABLE_PATTERN = re.compile(r"XX(?:市|县|元)?|\{\{[^}]+\}\}")


def _classify(block: str, scene: str, content: str, notes: str) -> str:
    """Map the source row to a stable knowledge type."""

    text = f"{block} {scene} {content} {notes}"
    if "禁止" in block or "黑名单" in scene or "不说" in scene:
        return "prohibition"
    if "话术" in block or "科普" in block:
        return "template"
    if "补偿" in block and any(token in text for token in ("第一步", "第二步", "第三步", "第四步", "递进")):
        return "state_machine"
    if "流程" in block or "执行" in block or "使用方式" in block:
        return "procedure"
    if "基础规则" in block and any(token in text for token in ("主营", "发货地", "产品")):
        return "fact"
    if "补偿金额" in scene or "金额分档" in scene:
        return "parameter"
    if "基础规则" in block:
        return "policy"
    if "售后规则" in block:
        return "rule"
    return "unknown"


def _risk_flags(content: str, notes: str) -> list[str]:
    """Detect claims requiring review before publication."""

    text = f"{content} {notes}"
    flags: list[str] = []
    if any(token in text for token in ("甲醛", "环保", "虚假宣传", "绝对", "保证")):
        flags.append("high_risk_claim")
    if "XX" in text or "约" in text or "预计" in text:
        flags.append("requires_verified_slot")
    if any(token in text for token in ("马上", "已经申请", "已联系", "帮您补发")):
        flags.append("action_evidence_required")
    return flags


def import_workbook(file_obj: BinaryIO, file_name: str, tenant_id: str = "default") -> list[KnowledgeUnit]:
    """Convert non-empty rows in an Excel sheet into reviewable knowledge units."""

    workbook = openpyxl.load_workbook(file_obj, data_only=True, read_only=True)
    units: list[KnowledgeUnit] = []
    for sheet in workbook.worksheets:
        header_row = None
        for row_number, row in enumerate(sheet.iter_rows(values_only=True), start=1):
            values = [str(value).strip() if value is not None else "" for value in row[:6]]
            if values[:2] == ["序号", "板块"]:
                header_row = row_number
                continue
            if header_row is None or not values[0].isdigit():
                continue
            sequence, block, scene, trigger, content, notes = values
            kind = _classify(block, scene, content, notes)
            risk_flags = _risk_flags(content, notes)
            variables = sorted(set(_VARIABLE_PATTERN.findall(f"{content} {notes}")))
            if _AMOUNT_PATTERN.search(content):
                variables.append("compensation_amount")
            location = f"{sheet.title}!A{row_number}:F{row_number}"
            source_text = " | ".join(values)
            source_key = hashlib.sha256(f"{file_name}\n{location}\n{source_text}".encode()).hexdigest()
            unit = KnowledgeUnit(
                knowledge_id=f"kn_{source_key[:16]}",
                tenant_id=tenant_id,
                domain="customer_service",
                kind=kind,  # type: ignore[arg-type]
                title=scene or f"来源记录 {sequence}",
                trigger=trigger,
                content=content,
                notes=notes,
                conditions=[trigger] if trigger else [],
                constraints=[notes] if notes else [],
                variables=sorted(set(variables)),
                risk_flags=risk_flags,
                source=SourceRef(
                    file_name=file_name,
                    location=location,
                    source_text=source_text,
                ),
                source_key=source_key,
                created_at=datetime.now(UTC),
            )
            units.append(unit)
    return units


def summarize_units(units: list[KnowledgeUnit]) -> tuple[dict[str, int], int]:
    """Return kind counts and the number of units needing clarification."""

    counts = Counter(unit.kind for unit in units)
    clarification_count = sum(1 for unit in units if unit.kind == "unknown" or "high_risk_claim" in unit.risk_flags)
    return dict(counts), clarification_count
