"""Deterministic draft-assembly helpers shared by the decision runtimes."""

from __future__ import annotations

import asyncio
import base64
import io
import ipaddress
import json
import mimetypes
import os
import re
import socket
from pathlib import Path
from typing import Any
from urllib.parse import unquote, urljoin, urlparse

import httpx

from cs_agent.schemas import Attachment, DecisionRequest, KnowledgeUnit

# Only customer-facing templates may ever become a customer draft directly.
# Internal rules/policies/facts instruct the model; pasting them leaked internal
# instructions like "不争辩不硬杠" to buyers in the no-LLM fallback path.
_REPLY_KINDS = {"template"}
_MAX_ATTACHMENT_IMAGES = 4
_MAX_ATTACHMENT_BYTES = 10 * 1024 * 1024
_MAX_PROMPT_IMAGE_EDGE = 1280
_MAX_PROMPT_IMAGE_BYTES = 512 * 1024
_PROMPT_JPEG_QUALITY = 82
_MAX_REMOTE_IMAGE_BYTES = 8 * 1024 * 1024
_LOCAL_ATTACHMENT_ID = re.compile(r"att_[0-9A-Za-z_-]{1,64}")
_IMAGE_SUFFIX_TYPES = {
    ".jpg": "image/jpeg",
    ".jpeg": "image/jpeg",
    ".png": "image/png",
    ".webp": "image/webp",
    ".gif": "image/gif",
    ".bmp": "image/bmp",
}


_INTERNAL_LINE_MARKERS = (
    "需人工确认", "待人工确认", "处理要点", "内部备注", "内部提示", "操作说明",
    "客服操作", "【内部", "[内部", "备注：", "注意：",
)


def _clean_reply(text: str | None) -> str | None:
    """Keep customer-facing text without chopping normal sentences containing '说明：'."""

    if not text:
        return None
    value = text.replace("```text", "").replace("```", "").strip()
    value = re.sub(r"^\s*(?:\*\*)?(?:回复草稿|客户回复|建议回复)(?:\*\*)?\s*[:：]?\s*", "", value, flags=re.I)
    # Cut only a trailing separator block, never a normal sentence with "说明：".
    separator_match = re.search(r"\n\s*---+\s*\n", value)
    if separator_match:
        value = value[:separator_match.start()]
    lines = []
    for line in value.splitlines():
        stripped = line.strip().lstrip("> ").replace("**", "")
        if not stripped:
            continue
        if re.match(r"^(?:回复草稿|客户回复|建议回复|处理要点|人工确认)\s*[:：]\s*$", stripped):
            continue
        if any(stripped.startswith(marker) for marker in _INTERNAL_LINE_MARKERS):
            # Skip the author's trailing note block (from first marker onwards).
            break
        lines.append(stripped)
    value = " ".join(lines).strip()
    value = re.sub(r"\{\s*已授权金额\s*\}", "XX", value)
    value = re.sub(r"\{\{?\s*(?:compensation_amount|amount)\s*\}?\}", "XX元", value, flags=re.I)
    return value or None


def _split_replies(text: str | None, count: int) -> list[str]:
    """Parse marked model output; deduplicate and avoid blind duplicate padding."""
    cleaned = (text or "").strip()
    if not cleaned:
        return []
    parts = re.split(r"\s*\[版本\s*\d+\]\s*", cleaned)
    cleaned_parts: list[str] = []
    for part in parts:
        item = _clean_reply(part)
        if item and item not in cleaned_parts:
            cleaned_parts.append(item)
    if not cleaned_parts:
        one = _clean_reply(cleaned)
        cleaned_parts = [one] if one else []
    if count <= 1:
        return cleaned_parts[:1]
    if len(cleaned_parts) < count and cleaned_parts:
        for variant in _local_reply_variants(cleaned_parts[0], count):
            if variant not in cleaned_parts and len(cleaned_parts) < count:
                cleaned_parts.append(variant)
    return cleaned_parts[:count] if cleaned_parts else []


def _local_reply_variants(reply: str, count: int) -> list[str]:
    """Keep deterministic fallback useful when no model endpoint is configured."""
    if count <= 1:
        return [reply]
    variants = [reply]
    openings = ("实在是很不好意思亲亲，", "亲亲，真的很不好意思，", "很抱歉给您带来困扰亲亲，")
    body = re.sub(r"^(?:实在是很不好意思亲亲，|亲亲，真的很不好意思，|很抱歉给您带来困扰亲亲，)", "", reply)
    for opening in openings:
        candidate = opening + body
        if candidate not in variants:
            variants.append(candidate)
        if len(variants) >= count:
            break
    return (variants + [reply] * count)[:count]


def _image_content_type(name: str, declared: str | None = None) -> str:
    value = (declared or "").split(";")[0].strip().lower()
    if value.startswith("image/"):
        return value
    suffix = Path(name).suffix.lower()
    guessed = _IMAGE_SUFFIX_TYPES.get(suffix) or mimetypes.guess_type(name)[0] or ""
    return guessed if guessed.startswith("image/") else ""


def _attachment_data_url(data: bytes, content_type: str) -> str:
    return f"data:{content_type};base64,{base64.b64encode(data).decode('ascii')}"


def _prepare_image_bytes(data: bytes, content_type: str) -> tuple[bytes, str]:
    """Downscale/compress oversized images for model prompts, safely falling back."""

    if len(data) <= _MAX_PROMPT_IMAGE_BYTES:
        try:
            from PIL import Image

            with Image.open(io.BytesIO(data)) as probe:
                if max(probe.size) <= _MAX_PROMPT_IMAGE_EDGE:
                    return data, content_type
        except Exception:  # noqa: BLE001 - invalid or unsupported image passes through
            return data, content_type
    try:
        from PIL import Image, ImageOps

        with Image.open(io.BytesIO(data)) as source:
            oriented = ImageOps.exif_transpose(source)
            if oriented.mode in {"RGBA", "LA"} or (oriented.mode == "P" and "transparency" in oriented.info):
                rgba = oriented.convert("RGBA")
                background = Image.new("RGB", rgba.size, (255, 255, 255))
                background.paste(rgba, mask=rgba.split()[-1])
                converted = background
            else:
                converted = oriented.convert("RGB")
            converted.thumbnail(
                (_MAX_PROMPT_IMAGE_EDGE, _MAX_PROMPT_IMAGE_EDGE),
                Image.Resampling.LANCZOS,
            )
            output = io.BytesIO()
            converted.save(output, format="JPEG", quality=_PROMPT_JPEG_QUALITY, optimize=True)
            compressed = output.getvalue()
            if len(compressed) < len(data):
                return compressed, "image/jpeg"
            return data, content_type
    except Exception:  # noqa: BLE001 - invalid or unsupported image passes through
        return data, content_type


def _local_attachment_path(root: Path, uri: str) -> Path | None:
    """Resolve a local file URI only when it stays inside the attachment root."""

    if not uri:
        return None
    try:
        parsed = urlparse(uri)
    except ValueError:
        return None
    if parsed.scheme == "file":
        raw_path = unquote(parsed.path)
        if not raw_path:
            return None
        candidate = Path(raw_path)
    elif parsed.scheme == "":
        candidate = root / uri
    else:
        return None
    try:
        resolved = candidate.resolve()
        root_resolved = root.resolve()
    except (OSError, RuntimeError):
        return None
    if not resolved.is_relative_to(root_resolved) or not resolved.is_file():
        return None
    return resolved


def _attachment_host_allowed(host: str) -> bool:
    configured = [
        item.strip().lower()
        for item in os.getenv("CS_AGENT_ATTACHMENT_HOSTS", "").split(",")
        if item.strip()
    ]
    if not configured:
        return True
    lowered = host.lower()
    return any(lowered == item or lowered.endswith(f".{item}") for item in configured)


def _attachment_auth_headers() -> dict[str, str]:
    """Parse optional auth headers for signed/private Qianniu CDN URLs.

    Configure ``CS_AGENT_ATTACHMENT_AUTH_HEADERS`` as a JSON object or as
    ``Header=Value;Header2=Value2``. Restrict hosts with
    ``CS_AGENT_ATTACHMENT_HOSTS`` so credentials are never sent elsewhere.
    """

    raw = os.getenv("CS_AGENT_ATTACHMENT_AUTH_HEADERS", "").strip()
    if not raw:
        return {}
    if raw.startswith("{"):
        try:
            parsed = json.loads(raw)
        except ValueError:
            return {}
        if not isinstance(parsed, dict):
            return {}
        return {
            str(key).strip(): str(value).strip()
            for key, value in parsed.items()
            if str(key).strip() and str(value).strip()
        }
    headers: dict[str, str] = {}
    for part in raw.split(";"):
        if "=" in part:
            key, value = part.split("=", 1)
            if key.strip() and value.strip():
                headers[key.strip()] = value.strip()
    return headers


def _attachment_allowed_ports() -> set[int]:
    raw = os.getenv("CS_AGENT_ATTACHMENT_ALLOWED_PORTS", "80,443")
    ports = {80, 443}
    for item in raw.split(","):
        try:
            port = int(item.strip())
        except ValueError:
            continue
        if 1 <= port <= 65535:
            ports.add(port)
    return ports


def _attachment_private_hosts_allowed() -> bool:
    return os.getenv("CS_AGENT_ATTACHMENT_ALLOW_PRIVATE_HOSTS", "").strip().lower() in {
        "1", "true", "yes", "on"
    }


async def _safe_remote_attachment_url(uri: str) -> str | None:
    """Reject non-public, credentialed or non-http(s) remote attachment URLs."""

    try:
        parsed = urlparse(uri)
    except ValueError:
        return None
    if (
        parsed.scheme not in {"http", "https"}
        or not parsed.hostname
        or parsed.username is not None
        or parsed.password is not None
    ):
        return None
    if parsed.port is not None and parsed.port not in _attachment_allowed_ports():
        return None
    if not _attachment_host_allowed(parsed.hostname):
        return None
    if _attachment_private_hosts_allowed():
        return uri
    port = parsed.port or (443 if parsed.scheme == "https" else 80)
    try:
        loop = asyncio.get_running_loop()
        infos = await loop.getaddrinfo(parsed.hostname, port, type=socket.SOCK_STREAM)
    except (OSError, UnicodeError):
        return None
    if not infos:
        return None
    for info in infos:
        try:
            address = ipaddress.ip_address(str(info[4][0]).split("%", 1)[0])
        except ValueError:
            return None
        if not address.is_global:
            return None
    return uri


async def _fetch_remote_image(uri: str) -> tuple[bytes, str] | None:
    current = uri
    headers = {"User-Agent": "cs-agent/1.0", **_attachment_auth_headers()}
    async with httpx.AsyncClient(timeout=3.0, follow_redirects=False) as client:
        for _ in range(3):
            safe = await _safe_remote_attachment_url(current)
            if safe is None:
                return None
            try:
                async with client.stream("GET", safe, headers=headers) as response:
                    if response.status_code in {301, 302, 303, 307, 308}:
                        location = response.headers.get("location")
                        if not location:
                            return None
                        current = urljoin(safe, location)
                        continue
                    response.raise_for_status()
                    content_type = (
                        (response.headers.get("content-type") or "").split(";")[0].strip().lower()
                    )
                    if not content_type.startswith("image/"):
                        content_type = _image_content_type(urlparse(safe).path)
                        if not content_type:
                            return None
                    chunks: list[bytes] = []
                    total = 0
                    async for chunk in response.aiter_bytes():
                        total += len(chunk)
                        if total > _MAX_REMOTE_IMAGE_BYTES:
                            return None
                        chunks.append(chunk)
                    data = b"".join(chunks)
                    return (data, content_type) if data else None
            except (httpx.HTTPError, OSError, ValueError):
                return None
    return None


async def _load_attachment_images(
    attachment_ids: list[str],
    attachments: list[Attachment] | None = None,
) -> list[str]:
    """Load bounded images from local uploads, local files, or safe public URLs."""

    root = Path(os.getenv("CS_AGENT_ATTACHMENT_DIR", "data/attachments"))
    metadata: dict[str, Attachment] = {}
    for item in attachments or []:
        if isinstance(item, Attachment):
            metadata[item.attachment_id] = item
        elif isinstance(item, dict):
            try:
                parsed = Attachment.model_validate(item)
            except ValueError:
                continue
            metadata[parsed.attachment_id] = parsed
    ordered_ids = list(dict.fromkeys([*attachment_ids, *metadata]))[:_MAX_ATTACHMENT_IMAGES]
    urls: list[str] = []
    for attachment_id in ordered_ids:
        attachment = metadata.get(attachment_id)
        if _LOCAL_ATTACHMENT_ID.fullmatch(attachment_id):
            matches = [path for path in root.glob(f"{attachment_id}.*") if path.is_file()]
            if matches:
                path = matches[0]
                try:
                    if path.stat().st_size <= _MAX_ATTACHMENT_BYTES:
                        declared = attachment.content_type if attachment else None
                        content_type = _image_content_type(path.name, declared) or "image/jpeg"
                        data = await asyncio.to_thread(path.read_bytes)
                        data, content_type = await asyncio.to_thread(
                            _prepare_image_bytes, data, content_type
                        )
                        urls.append(_attachment_data_url(data, content_type))
                except OSError:
                    pass
                continue
        if attachment is None or not attachment.uri:
            continue
        if attachment.content_type and not attachment.content_type.lower().startswith("image/"):
            continue
        parsed_uri = urlparse(attachment.uri)
        if parsed_uri.scheme in {"http", "https"}:
            fetched = await _fetch_remote_image(attachment.uri)
            if fetched is None:
                continue
            data, detected_type = fetched
            content_type = (
                attachment.content_type.lower()
                if attachment.content_type.lower().startswith("image/")
                else detected_type
            )
            data, content_type = await asyncio.to_thread(_prepare_image_bytes, data, content_type)
            urls.append(_attachment_data_url(data, content_type))
        elif parsed_uri.scheme in {"", "file"}:
            path = _local_attachment_path(root, attachment.uri)
            if path is None:
                continue
            try:
                if path.stat().st_size > _MAX_ATTACHMENT_BYTES:
                    continue
                data = await asyncio.to_thread(path.read_bytes)
            except OSError:
                continue
            content_type = _image_content_type(path.name, attachment.content_type)
            if content_type:
                data, content_type = await asyncio.to_thread(
                    _prepare_image_bytes, data, content_type
                )
                urls.append(_attachment_data_url(data, content_type))
    return urls


def _topic(text: str, unit: KnowledgeUnit | None) -> str:
    value = f"{text} {(unit.title if unit else '')} {(unit.content if unit else '')}"
    if any(token in value for token in ("少件", "配件", "五金", "缺少")):
        return "配件缺失"
    if any(token in value for token in ("物流", "发货", "到货", "中转", "快递")):
        return "物流时效"
    if any(token in value for token in ("划痕", "掉漆", "破损", "磕碰", "损坏")):
        return "商品破损"
    if any(token in value for token in ("退货", "退款", "退换")):
        return "退换货"
    return "售后问题"


def _find_fact(facts: list[dict[str, Any]] | None, kind: str) -> dict[str, Any] | None:
    for fact in facts or []:
        if isinstance(fact, dict) and fact.get("kind") == kind:
            return fact
    return None


def _recommended_action(
    request: DecisionRequest,
    best: KnowledgeUnit | None,
    order_ids: list[str],
    facts: list[dict[str, Any]] | None = None,
) -> str:
    """Return a very short operator action hint; details remain in action steps."""

    if len(order_ids) != 1:
        return "核对订单"
    if any(token in request.message for token in ("图片", "照片")):
        return "查看图片"
    topic = _topic(request.message, best)
    if topic == "配件缺失":
        return "核对配件"
    if topic == "物流时效":
        logistics = _find_fact(facts, "logistics")
        if logistics and any(logistics.get(key) for key in ("status", "company", "nodes")):
            return "同步物流"
        return "查询物流"
    if topic == "商品破损":
        return "确认破损"
    if topic == "退换货":
        return "处理退换"
    if best:
        return "按知识处理"
    return "补充信息"


def _action_steps(
    request: DecisionRequest,
    best: KnowledgeUnit | None,
    order_ids: list[str],
    facts: list[dict[str, Any]] | None = None,
) -> list[str]:
    steps: list[str] = []
    if len(order_ids) != 1:
        steps.append("检查系统是否已关联当前消息对应的唯一订单。")
    if request.attachment_ids:
        steps.append("查看客户图片或附件，确认问题类型和严重程度。")
    order_fact = _find_fact(facts, "order")
    if order_fact:
        details: list[str] = []
        status = str(order_fact.get("status") or "").strip()
        if status:
            details.append(f"状态 {status}")
        titles = [
            str(item.get("title") or "").strip()
            for item in order_fact.get("items") or []
            if isinstance(item, dict) and str(item.get("title") or "").strip()
        ]
        if titles:
            details.append(f"商品 {titles[0]}")
        if details:
            steps.append("当前订单事实：" + "，".join(details) + "，请据此核实。")
    topic = _topic(request.message, best)
    if any(token in request.message for token in ("图片", "照片")):
        if not request.attachment_ids:
            steps.append("请先获取并查看清晰图片，再判断是否适用破损规则。")
    elif topic == "配件缺失":
        steps.append("核对缺少的配件名称和数量，确认后发起补发。")
    elif topic == "物流时效":
        logistics = _find_fact(facts, "logistics")
        if logistics and any(logistics.get(key) for key in ("status", "company", "nodes")):
            company = str(logistics.get("company") or "").strip() or "物流"
            status = str(logistics.get("status") or "").strip() or "状态未知"
            nodes = logistics.get("nodes") if isinstance(logistics.get("nodes"), list) else []
            node_hint = f"{len(nodes)} 条节点" if nodes else "暂无节点"
            steps.append(f"已获取物流事实（{company}，{status}，{node_hint}），只引用真实返回信息。")
        else:
            steps.append("查询真实物流节点，只引用平台或物流返回的信息。")
    elif topic == "商品破损":
        steps.append("区分轻微外观问题和结构性损坏，再选择对应规则。")
    elif best:
        steps.append(f"适用知识：{best.title}。")
    return steps


def _clarifying_reply(request: DecisionRequest, order_ids: list[str]) -> str:
    needs_photo = any(token in request.message for token in ("图片", "照片", "破损", "划痕"))
    if needs_photo:
        return "麻烦您上传一张能看清问题位置和范围的照片，我核实后马上为您处理。"
    return "我先帮您核实具体情况，请稍等，确认后给您明确的处理方案。"


def _reply_cautions(
    candidates: list[KnowledgeUnit], order_ids: list[str], has_attachment: bool, topic: str, reply_draft: str | None
) -> list[str]:
    cautions: list[str] = []
    if has_attachment:
        cautions.append("先查看图片或附件；无法判断严重程度时转人工。")
    elif topic == "商品破损" and reply_draft and any(token in reply_draft for token in ("图片", "照片")):
        cautions.append("先获取并查看清晰图片，确认严重程度后再发送。")
    if topic == "物流时效" and any("requires_verified_slot" in unit.risk_flags for unit in candidates):
        cautions.append("只能填写和引用真实物流节点、地点和预计时效。")
    elif reply_draft and ("XX" in reply_draft or "补偿" in reply_draft) and any(
        "requires_verified_slot" in unit.risk_flags or "XX" in unit.content for unit in candidates
    ):
        cautions.append("如果涉及补偿，先替换为已授权的实际金额。")
    if any("action_evidence_required" in unit.risk_flags for unit in candidates):
        cautions.append("确认补发、联系物流等动作已经实际执行，不要提前承诺。")
    return cautions
