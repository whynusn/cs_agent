//! Canonical customer-service intents and deterministic keyword scoring.

const INTENT_KEYWORDS: &[(&str, &[&str])] = &[
    (
        "product_identity",
        &[
            "主营",
            "什么牌子",
            "品牌",
            "厂家",
            "工厂",
            "产地",
            "发货地",
            "南康",
            "你是哪",
            "店铺身份",
            "卖什么的",
            "卖什么家具",
        ],
    ),
    (
        "logistics_delay",
        &[
            "物流",
            "货到哪里",
            "货到哪",
            "到哪了",
            "什么时候送",
            "什么时候到",
            "多久能到",
            "几天到",
            "几天能到",
            "发货",
            "催单",
            "催发",
            "中转",
            "超期",
            "逾期",
            "迟迟不发",
            "还没发",
            "没发货",
            "加急",
            "怎么还不",
            "走车",
            "卸车",
            "快递到哪",
            "还没到",
            "发出去",
            "十几天",
            "好多天",
            "几天了",
            "没动静",
            "物流不动",
            "卡在中转",
        ],
    ),
    (
        "damage_minor",
        &[
            "小划痕",
            "划痕",
            "刮花",
            "掉漆",
            "小掉漆",
            "轻微磕碰",
            "小磕碰",
            "轻微破损",
            "擦伤",
            "小瑕疵",
            "表面磕碰",
        ],
    ),
    (
        "damage_severe",
        &[
            "凹坑",
            "凹陷",
            "起皮",
            "开裂",
            "裂开",
            "裂缝",
            "断裂",
            "断了",
            "严重破损",
            "重度",
            "破损严重",
            "缺角",
            "掉块",
            "崩边",
            "粘不住",
            "修不好",
            "磕坏",
        ],
    ),
    (
        "material_dispute",
        &[
            "材质",
            "贴皮",
            "板材",
            "和描述不一样",
            "描述不符",
            "与描述不符",
            "和页面不符",
            "页面不符",
            "货不对板",
            "虚假宣传",
            "不是实木",
            "假实木",
            "密度板",
            "颗粒板",
            "介绍不符",
            "夸大材质",
        ],
    ),
    (
        "natural_traits",
        &[
            "结疤",
            "树疤",
            "色差",
            "颜色不一样",
            "颜色不一",
            "纹理不同",
            "味道",
            "气味",
            "异味",
            "不环保",
            "甲醛",
            "刺鼻",
            "散味",
        ],
    ),
    (
        "shipping_fee",
        &[
            "运费",
            "送装费",
            "安装费",
            "上楼费",
            "搬楼费",
            "超区",
            "偏远",
            "村镇",
            "农村",
            "能送吗",
            "送到吗",
            "包送",
            "送货上门吗",
            "邮费",
            "送装多少钱",
            "送货还要",
        ],
    ),
    (
        "emotion_complaint",
        &[
            "投诉",
            "小二",
            "曝光",
            "差评",
            "12315",
            "消协",
            "律师",
            "起诉",
            "坑人",
            "骗子",
            "气死",
            "太生气",
            "生气",
            "气人",
            "火大",
            "气愤",
            "耽误",
            "太过分",
            "欺人太甚",
        ],
    ),
    (
        "missing_parts",
        &[
            "少件",
            "缺件",
            "少发",
            "漏发",
            "配件",
            "五金",
            "螺丝",
            "螺母",
            "铰链",
            "滑轨",
            "说明书",
            "装不上",
            "少零件",
            "缺零件",
        ],
    ),
    (
        "product_function",
        &["usb", "充电", "接口", "通电", "插手机"],
    ),
    (
        "product_structure",
        &["木方", "偷工减料", "竖料", "骨架", "内部结构", "支撑骨架"],
    ),
    (
        "compensation_negotiation",
        &[
            "补偿",
            "赔付",
            "赔偿",
            "赔多少",
            "太少",
            "再加点",
            "加点钱",
            "便宜点",
            "加点补偿",
            "金额低",
            "不接受这个金额",
        ],
    ),
    (
        "return_refund",
        &["退货", "退款", "退换货", "换货", "拒收", "不想要了", "退掉"],
    ),
];

fn specific_bonus(intent: &str) -> f64 {
    match intent {
        "damage_severe" => 1.4,
        "damage_minor" => 1.2,
        "material_dispute" => 1.3,
        "natural_traits" => 1.2,
        "shipping_fee" => 1.2,
        "missing_parts" => 1.2,
        "product_structure" => 1.3,
        "product_function" => 1.3,
        "emotion_complaint" => 1.2,
        _ => 1.0,
    }
}

pub fn intent_keywords(intent: &str) -> &'static [&'static str] {
    INTENT_KEYWORDS
        .iter()
        .find(|(name, _)| *name == intent)
        .map(|(_, keywords)| *keywords)
        .unwrap_or(&[])
}

pub fn detect_intents(text: &str) -> Vec<(String, f64)> {
    let lowered = text.to_lowercase();
    let mut scores: Vec<(String, f64)> = Vec::new();
    for (intent, terms) in INTENT_KEYWORDS {
        let mut score = 0.0;
        for term in *terms {
            let lowered_term = term.to_lowercase();
            let count = lowered.matches(&lowered_term).count();
            if count > 0 {
                let chars = term.chars().count().min(6) as f64;
                score += count as f64 * (1.0 + chars * 0.5);
            }
        }
        if score > 0.0 {
            scores.push(((*intent).to_string(), score * specific_bonus(intent)));
        }
    }
    scores.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    scores
}

pub fn detect_intent(text: &str) -> String {
    detect_intents(text)
        .into_iter()
        .next()
        .map(|(intent, _)| intent)
        .unwrap_or_else(|| "general".to_string())
}
