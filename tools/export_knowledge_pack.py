"""Export published Python knowledge units as versioned JSON packs for the Rust backend.

Usage:
  PYTHONPATH=src .venv/bin/python tools/export_knowledge_pack.py \
      --excel docs/reference/样例知识源/家具电商售后AI客服规则表.xlsx \
      --excel-out native/csagent-server/tests/fixtures/excel_knowledge_pack.json \
      --builtin-out native/csagent-server/tests/fixtures/builtin_knowledge_pack.json
"""

from __future__ import annotations

import argparse
import json
import tempfile
from datetime import UTC, datetime
from io import BytesIO
from pathlib import Path
from typing import Any

from cs_agent.knowledge.service import seed_reply_style_knowledge, seed_service_sop_knowledge
from cs_agent.knowledge.xlsx_import import import_workbook
from cs_agent.storage.sqlite import SQLiteStore


def _unit_payload(unit: Any) -> dict[str, Any]:
    data = unit.model_dump(mode="json")
    data["status"] = "published"
    return data


def _pack(units: list[Any], *, source: str) -> dict[str, Any]:
    return {
        "pack_version": f"{source}-{len(units)}-v1",
        "generated_at": datetime.now(UTC).isoformat(),
        "source": source,
        "units": [_unit_payload(unit) for unit in units],
    }


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--excel", required=True)
    parser.add_argument("--excel-out", required=True)
    parser.add_argument("--builtin-out", required=True)
    args = parser.parse_args()

    excel_path = Path(args.excel)
    excel_units = import_workbook(BytesIO(excel_path.read_bytes()), excel_path.name)
    Path(args.excel_out).parent.mkdir(parents=True, exist_ok=True)
    Path(args.excel_out).write_text(
        json.dumps(_pack(excel_units, source=excel_path.name), ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )

    with tempfile.TemporaryDirectory() as tmp:
        store = SQLiteStore(Path(tmp) / "builtin.sqlite3")
        seed_reply_style_knowledge(store)
        seed_service_sop_knowledge(store)
        builtin_units = store.list_knowledge(tenant_id="default", status="published")
    Path(args.builtin_out).write_text(
        json.dumps(_pack(builtin_units, source="builtin"), ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )


if __name__ == "__main__":
    main()
