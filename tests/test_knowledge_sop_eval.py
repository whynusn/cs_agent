"""Golden question-to-knowledge evaluation for built-in service SOPs."""

from __future__ import annotations

from cs_agent.knowledge.retrieval import detect_topic, retrieve
from cs_agent.knowledge.service import seed_reply_style_knowledge, seed_service_sop_knowledge
from cs_agent.schemas import KnowledgeUnit
from cs_agent.storage.sqlite import SQLiteStore

_GOLDEN = (
    ("我的快递三天没动了，什么时候能到？", "logistics", "kn_builtin_sop_logistics_delay_v1"),
    ("催单，怎么还不发货", "logistics", "kn_builtin_sop_logistics_delay_v1"),
    ("想申请退货退款，运费谁承担？", "return_refund", "kn_builtin_sop_return_refund_v1"),
    ("可以换货吗，怎么办理？", "return_refund", "kn_builtin_sop_return_refund_v1"),
    ("发票怎么开，能开专票吗？", "invoice", "kn_builtin_sop_invoice_v1"),
    ("报销需要税号和电子发票", "invoice", "kn_builtin_sop_invoice_v1"),
    ("赠品没送给我，能补发吗？", "gift", "kn_builtin_sop_gift_v1"),
    ("赠品没收到", "gift", "kn_builtin_sop_gift_v1"),
    ("装不上，需要上门安装师傅吗？", "installation", "kn_builtin_sop_installation_v1"),
    ("螺丝和说明书少发了", "missing_parts", "kn_builtin_sop_missing_parts_v1"),
    ("颜色和图片有色差，尺码也拿不准", "quality", "kn_builtin_sop_color_size_v1"),
    ("补偿多少钱，能赔我吗？", "compensation", "kn_builtin_sop_compensation_v1"),
    ("做工不精细，表面粗糙怎么处理", "quality", "kn_builtin_workmanship_reply_v1"),
)


def _seeded_units(tmp_path) -> list[KnowledgeUnit]:
    store = SQLiteStore(tmp_path / "knowledge-eval.sqlite3")
    seed_reply_style_knowledge(store)
    seed_service_sop_knowledge(store)
    return store.list_knowledge(tenant_id="default", status="published")


def test_builtin_sop_golden_retrieval_set(tmp_path):
    units = _seeded_units(tmp_path)
    assert len(units) >= 12
    for query, expected_topic, expected_id in _GOLDEN:
        assert detect_topic(query) == expected_topic, query
        hits = retrieve(query, units, limit=3)
        assert hits, query
        assert hits[0].knowledge_id == expected_id, (query, [u.knowledge_id for u in hits])


def test_builtin_sops_avoid_unauthorized_commitments(tmp_path):
    units = _seeded_units(tmp_path)
    sops = [unit for unit in units if "builtin:sop-" in (unit.source_key or "")]
    assert len(sops) == 8
    for unit in sops:
        assert unit.constraints, unit.knowledge_id
        assert "不得" in " ".join(unit.constraints), unit.knowledge_id
    risky = {unit.knowledge_id for unit in sops if unit.risk_flags}
    assert "kn_builtin_sop_compensation_v1" in risky
    assert "kn_builtin_sop_return_refund_v1" in risky
