"""Canonical customer-service business intents shared by retrieval and SOP runtime."""

from __future__ import annotations

INTENT_LABELS: dict[str, str] = {
    "general": "通用咨询",
    "product_identity": "产品与店铺身份",
    "logistics_delay": "物流时效与催单",
    "damage_minor": "轻度运输破损",
    "damage_severe": "重度运输破损",
    "material_dispute": "材质与宣传争议",
    "natural_traits": "实木天然特性与气味",
    "shipping_fee": "运费与送装费",
    "emotion_complaint": "客户情绪激动与投诉",
    "missing_parts": "配件五金缺失",
    "product_function": "产品功能使用",
    "product_structure": "产品内部结构",
    "compensation_negotiation": "补偿协商与递进",
    "return_refund": "退货退款诉求",
}

# Multi-character phrases (plus normalized lowercase ascii terms) scored per intent.
INTENT_KEYWORDS: dict[str, tuple[str, ...]] = {
    "product_identity": (
        "主营", "什么牌子", "品牌", "厂家", "工厂", "产地", "发货地", "南康",
        "你是哪", "店铺身份", "卖什么的", "卖什么家具",
    ),
    "logistics_delay": (
        "物流", "货到哪里", "货到哪", "到哪了", "什么时候送", "什么时候到",
        "多久能到", "几天到", "几天能到", "发货", "催单", "催发", "中转",
        "超期", "逾期", "迟迟不发", "还没发", "没发货", "加急", "怎么还不",
        "走车", "卸车", "快递到哪", "还没到", "发出去", "十几天", "好多天",
        "几天了", "没动静", "物流不动", "卡在中转",
    ),
    "damage_minor": (
        "小划痕", "划痕", "刮花", "掉漆", "小掉漆", "轻微磕碰", "小磕碰",
        "轻微破损", "擦伤", "小瑕疵", "表面磕碰",
    ),
    "damage_severe": (
        "凹坑", "凹陷", "起皮", "开裂", "裂开", "裂缝", "断裂", "断了",
        "严重破损", "重度", "破损严重", "缺角", "掉块", "崩边", "粘不住",
        "修不好", "磕坏",
    ),
    "material_dispute": (
        "材质", "贴皮", "板材", "和描述不一样", "描述不符", "与描述不符",
        "和页面不符", "页面不符", "货不对板", "虚假宣传", "不是实木", "假实木",
        "密度板", "颗粒板", "介绍不符", "夸大材质",
    ),
    "natural_traits": (
        "结疤", "树疤", "色差", "颜色不一样", "颜色不一", "纹理不同", "味道",
        "气味", "异味", "不环保", "甲醛", "刺鼻", "散味",
    ),
    "shipping_fee": (
        "运费", "送装费", "安装费", "上楼费", "搬楼费", "超区", "偏远",
        "村镇", "农村", "能送吗", "送到吗", "包送", "送货上门吗", "邮费",
        "送装多少钱", "送货还要",
    ),
    "emotion_complaint": (
        "投诉", "小二", "曝光", "差评", "12315", "消协", "律师", "起诉",
        "坑人", "骗子", "气死", "太生气", "生气", "气人", "火大", "气愤",
        "耽误", "太过分", "欺人太甚",
    ),
    "missing_parts": (
        "少件", "缺件", "少发", "漏发", "配件", "五金", "螺丝", "螺母",
        "铰链", "滑轨", "说明书", "装不上", "少零件", "缺零件",
    ),
    "product_function": ("usb", "充电", "接口", "通电", "插手机"),
    "product_structure": ("木方", "偷工减料", "竖料", "骨架", "内部结构", "支撑骨架"),
    "compensation_negotiation": (
        "补偿", "赔付", "赔偿", "赔多少", "太少", "再加点", "加点钱",
        "便宜点", "加点补偿", "金额低", "不接受这个金额",
    ),
    "return_refund": ("退货", "退款", "退换货", "换货", "拒收", "不想要了", "退掉"),
}

# Intents that are more specific than generic logistics/quality mentions.
_SPECIFIC_BONUS: dict[str, float] = {
    "damage_severe": 1.4,
    "damage_minor": 1.2,
    "material_dispute": 1.3,
    "natural_traits": 1.2,
    "shipping_fee": 1.2,
    "missing_parts": 1.2,
    "product_structure": 1.3,
    "product_function": 1.3,
    "emotion_complaint": 1.2,
}


def detect_intents(text: str) -> list[tuple[str, float]]:
    """Score all canonical intents for a customer utterance, highest first."""

    lowered = str(text or "").lower()
    scores: list[tuple[str, float]] = []
    for intent, terms in INTENT_KEYWORDS.items():
        score = 0.0
        for term in terms:
            count = lowered.count(term.lower())
            if count:
                score += count * (1.0 + min(len(term), 6) * 0.5)
        if score > 0:
            score *= _SPECIFIC_BONUS.get(intent, 1.0)
            scores.append((intent, score))
    scores.sort(key=lambda item: item[1], reverse=True)
    return scores


def detect_intent(text: str) -> str:
    """Return the top canonical intent or ``general`` when nothing matches."""

    ranked = detect_intents(text)
    return ranked[0][0] if ranked else "general"
