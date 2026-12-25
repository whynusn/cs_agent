"""Small, optional LLM endpoint adapter with persisted local configuration."""

from __future__ import annotations

import json
from collections.abc import AsyncIterator
from dataclasses import dataclass
from typing import Any

import httpx

from cs_agent.decision.context import (
    context_budget_chars,
    fit_prompt_context,
    sanitize_history,
    session_context,
)
from cs_agent.decision.fact_source import fact_freshness_cautions
from cs_agent.schemas import LLMConfigResponse, LLMConfigUpdate
from cs_agent.storage.sqlite import SQLiteStore


@dataclass(slots=True)
class LLMConfig:
    enabled: bool = False
    provider: str = "none"
    base_url: str = ""
    model: str = ""
    api_key: str = ""
    timeout_seconds: float = 8.0
    stream: bool = False


class LLMEndpointError(RuntimeError):
    """Safe, user-facing endpoint failure without carrying credentials."""

    def __init__(self, status_code: int, message: str) -> None:
        super().__init__(message)
        self.status_code = status_code
        self.message = message


def _to_ollama_messages(messages: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Convert OpenAI-style multimodal/tool messages into Ollama native format."""

    out: list[dict[str, Any]] = []
    for raw in messages:
        item = dict(raw)
        content = item.get("content")
        if isinstance(content, list):
            texts: list[str] = []
            images: list[str] = []
            for part in content:
                if isinstance(part, str):
                    texts.append(part)
                    continue
                if not isinstance(part, dict):
                    continue
                if part.get("type") == "text":
                    texts.append(str(part.get("text") or ""))
                elif part.get("type") == "image_url":
                    url = str((part.get("image_url") or {}).get("url") or "")
                    if url.startswith("data:") and ";base64," in url:
                        images.append(url.split(";base64,", 1)[1])
            item["content"] = "\n".join(text for text in texts if text)
            if images:
                item["images"] = images
        if item.get("role") == "assistant" and item.get("tool_calls"):
            cleaned_calls = []
            for tc in item["tool_calls"]:
                fn = (tc or {}).get("function") or {}
                args = fn.get("arguments", {})
                if isinstance(args, str):
                    try:
                        args = json.loads(args)
                    except ValueError:
                        args = {}
                cleaned_calls.append({"function": {"name": fn.get("name", ""), "arguments": args}})
            item["tool_calls"] = cleaned_calls
            if item.get("content") is None:
                item["content"] = ""
        out.append(item)
    return out


def _extract_message_from_body(body: dict[str, Any], *, is_ollama: bool) -> dict[str, Any]:
    """Normalize OpenAI/Ollama chat responses into one assistant message dict."""

    if is_ollama:
        msg = body.get("message") or {}
        raw_calls = msg.get("tool_calls") or []
        normalized_calls = []
        for index, tc in enumerate(raw_calls):
            fn = (tc or {}).get("function") or {}
            args = fn.get("arguments", {})
            if isinstance(args, str):
                try:
                    args = json.loads(args)
                except ValueError:
                    args = {}
            normalized_calls.append({
                "id": str((tc or {}).get("id") or f"call_{index}"),
                "type": "function",
                "function": {"name": str(fn.get("name") or ""), "arguments": args},
            })
        content = str(msg.get("content") or "")
    else:
        choices = body.get("choices") or []
        msg = (choices[0] if choices else {}).get("message") or {}
        raw_calls = msg.get("tool_calls") or []
        normalized_calls = []
        for index, tc in enumerate(raw_calls):
            fn = (tc or {}).get("function") or {}
            args = fn.get("arguments", "{}")
            if isinstance(args, str):
                try:
                    args = json.loads(args)
                except ValueError:
                    args = {}
            elif not isinstance(args, dict):
                args = {}
            normalized_calls.append({
                "id": str((tc or {}).get("id") or f"call_{index}"),
                "type": "function",
                "function": {"name": str(fn.get("name") or ""), "arguments": args},
            })
        content = str(msg.get("content") or "")
    # Canonical assistant message with OpenAI wire-format tool_calls (arguments JSON string).
    wire_calls = [
        {
            "id": tc["id"],
            "type": "function",
            "function": {"name": tc["function"]["name"], "arguments": json.dumps(tc["function"]["arguments"], ensure_ascii=False)},
        }
        for tc in normalized_calls
    ]
    return {
        "role": "assistant",
        "content": content,
        "tool_calls": normalized_calls,
        "wire_message": ({"role": "assistant", "content": content or "", "tool_calls": wire_calls} if wire_calls else {"role": "assistant", "content": content}),
    }


class LLMService:
    """Persist and call OpenAI-compatible or Ollama endpoints on demand."""

    PREFIX = "llm."

    def __init__(self, store: SQLiteStore) -> None:
        self.store = store

    def config(self) -> LLMConfig:
        get = self.store.get_setting
        try:
            timeout = float(get(self.PREFIX + "timeout_seconds", "8") or "8")
        except ValueError:
            timeout = 8.0
        return LLMConfig(
            enabled=(get(self.PREFIX + "enabled", "false") or "false").lower() == "true",
            provider=get(self.PREFIX + "provider", "none") or "none",
            base_url=get(self.PREFIX + "base_url", "") or "",
            model=get(self.PREFIX + "model", "") or "",
            api_key=get(self.PREFIX + "api_key", "") or "",
            timeout_seconds=max(1.0, min(timeout, 120.0)),
            stream=(get(self.PREFIX + "stream", "false") or "false").lower() == "true",
        )

    def safe_config(self) -> LLMConfigResponse:
        value = self.config()
        return LLMConfigResponse(
            enabled=value.enabled,
            provider=value.provider if value.provider in {"none", "openai_compatible", "ollama"} else "none",
            base_url=value.base_url,
            model=value.model,
            api_key_configured=bool(value.api_key),
            timeout_seconds=value.timeout_seconds,
            stream=value.stream,
        )

    def save(self, update: LLMConfigUpdate) -> LLMConfigResponse:
        current = self.config()
        values = {
            "enabled": str(update.enabled).lower(),
            "provider": update.provider,
            "base_url": update.base_url.strip().rstrip("/"),
            "model": update.model.strip(),
            "api_key": current.api_key if update.api_key is None else update.api_key.strip(),
            "timeout_seconds": str(update.timeout_seconds),
            "stream": str(update.stream).lower(),
        }
        for key, value in values.items():
            self.store.set_setting(self.PREFIX + key, value)
        return self.safe_config()

    async def test(self) -> dict[str, Any]:
        config = self.config()
        if not config.enabled or config.provider == "none":
            return {"ok": False, "message": "请先启用并配置一个模型端点。"}
        try:
            text = await self.complete(
                system="你是连接测试助手，只需回复：连接成功。",
                user="请检查当前模型端点是否可用。",
            )
            return {"ok": True, "message": "模型端点连接成功。", "preview": text[:120]}
        except LLMEndpointError as exc:
            return {"ok": False, "message": exc.message}
        except httpx.HTTPStatusError as exc:
            return {"ok": False, "message": self._http_error_message(exc)}
        except httpx.TimeoutException:
            return {"ok": False, "message": "模型端点连接超时，请检查地址或网络。"}
        except httpx.RequestError:
            return {"ok": False, "message": "模型端点无法连接，请检查地址和服务状态。"}
        except Exception as exc:  # noqa: BLE001 - API boundary returns a safe error
            return {"ok": False, "message": f"模型端点连接失败：{type(exc).__name__}"}

    async def complete(self, *, system: str, user: str | list[dict[str, Any]]) -> str:
        result = await self.complete_message(
            messages=[{"role": "system", "content": system}, {"role": "user", "content": user}],
            tools=None,
        )
        content = str(result.get("content") or "").strip()
        if not content and not result.get("tool_calls"):
            raise RuntimeError("llm_empty_response")
        return content

    async def complete_message(
        self, *, messages: list[dict[str, Any]], tools: list[dict[str, Any]] | None = None
    ) -> dict[str, Any]:
        """Call the configured endpoint with full message history and optional native tools."""

        config = self.config()
        if not config.enabled or config.provider == "none":
            raise RuntimeError("llm_disabled")
        if not config.base_url or not config.model:
            raise RuntimeError("llm_endpoint_incomplete")
        is_ollama = config.provider == "ollama"
        url = config.base_url.rstrip("/") + ("/api/chat" if is_ollama else "/chat/completions")
        wire_messages = _to_ollama_messages(messages) if is_ollama else messages
        payload: dict[str, Any] = {
            "model": config.model,
            "messages": wire_messages,
            "stream": False,
        }
        if is_ollama:
            payload["options"] = {"temperature": 0.1}
        else:
            payload["temperature"] = 0.1
        if tools:
            payload["tools"] = tools
        headers: dict[str, str] = {"Authorization": f"Bearer {config.api_key}"} if config.api_key else {}
        async with httpx.AsyncClient(timeout=config.timeout_seconds) as client:
            try:
                response = await client.post(url, json=payload, headers=headers)
                response.raise_for_status()
            except httpx.HTTPStatusError as exc:
                raise LLMEndpointError(exc.response.status_code, self._http_error_message(exc)) from exc
            except httpx.TimeoutException as exc:
                raise LLMEndpointError(0, "模型端点连接超时，请检查地址或网络。") from exc
            except httpx.RequestError as exc:
                raise LLMEndpointError(0, "模型端点无法连接，请检查地址和服务状态。") from exc
            body = response.json()
        return _extract_message_from_body(body, is_ollama=is_ollama)

    async def stream_complete(self, *, system: str, user: str | list[dict[str, Any]]) -> AsyncIterator[str]:
        """Yield text deltas from OpenAI SSE or Ollama NDJSON streams."""

        config = self.config()
        if not config.enabled or config.provider == "none":
            raise RuntimeError("llm_disabled")
        if not config.base_url or not config.model:
            raise RuntimeError("llm_endpoint_incomplete")
        is_ollama = config.provider == "ollama"
        if is_ollama:
            url = config.base_url.rstrip("/") + "/api/chat"
            payload: dict[str, Any] = {
                "model": config.model,
                "messages": _to_ollama_messages(
                    [{"role": "system", "content": system}, {"role": "user", "content": user}]
                ),
                "stream": True,
            }
            headers: dict[str, str] = {}
        else:
            url = config.base_url.rstrip("/") + "/chat/completions"
            payload = {
                "model": config.model,
                "messages": [{"role": "system", "content": system}, {"role": "user", "content": user}],
                "temperature": 0.1,
                "stream": True,
            }
            headers = {"Authorization": f"Bearer {config.api_key}"} if config.api_key else {}
        async with httpx.AsyncClient(timeout=config.timeout_seconds) as client:
            try:
                async with client.stream("POST", url, json=payload, headers=headers) as response:
                    response.raise_for_status()
                    async for line in response.aiter_lines():
                        stripped = line.strip()
                        if not stripped:
                            continue
                        if is_ollama:
                            data = stripped
                        else:
                            if not stripped.startswith("data:"):
                                continue
                            data = stripped[5:].strip()
                        if not data or data == "[DONE]":
                            continue
                        try:
                            body = json.loads(data)
                        except json.JSONDecodeError:
                            continue
                        if is_ollama:
                            delta = ((body.get("message") or {}).get("content") or "")
                        else:
                            choices = body.get("choices") or []
                            delta = (((choices[0] if choices else {}).get("delta") or {}).get("content") or "")
                        if delta:
                            yield str(delta)
            except httpx.HTTPStatusError as exc:
                raise LLMEndpointError(exc.response.status_code, self._http_error_message(exc)) from exc
            except httpx.TimeoutException as exc:
                raise LLMEndpointError(0, "模型端点连接超时，请检查地址或网络。") from exc
            except httpx.RequestError as exc:
                raise LLMEndpointError(0, "模型端点无法连接，请检查地址和服务状态。") from exc

    @staticmethod
    def _http_error_message(error: httpx.HTTPStatusError) -> str:
        """Translate common provider errors without exposing response headers or secrets."""

        status = error.response.status_code
        detail = ""
        try:
            body = error.response.json()
            if isinstance(body, dict):
                error_body = body.get("error") if isinstance(body.get("error"), dict) else body
                detail = str(error_body.get("message") or error_body.get("detail") or "")
        except ValueError:
            detail = ""
        if status in {401, 403}:
            return f"模型端点返回 {status}：API 密钥无效、已过期或没有该模型的访问权限。{detail[:180]}"
        if status == 404:
            return "模型端点返回 404：请检查服务地址是否包含正确的 API 路径。"
        if status == 429:
            return "模型端点返回 429：请求过于频繁或额度不足。"
        if status >= 500:
            return f"模型端点返回 {status}：服务暂时不可用。"
        return f"模型端点返回 {status}：{detail[:180] or '请求未被接受。'}"


def decision_prompt(
    message: str,
    evidence: list[dict[str, Any]],
    conversation: dict[str, Any],
    reply_count: int = 1,
    image_data_urls: list[str] | None = None,
    history: list[dict[str, Any]] | None = None,
    tool_results: list[dict[str, Any]] | None = None,
    *,
    order_ids: list[str] | None = None,
    product_ids: list[str] | None = None,
    missing_facts: list[str] | None = None,
    risk_flags: list[str] | None = None,
    reply_cautions: list[str] | None = None,
    attachment_count: int = 0,
    history_summary: str | None = None,
) -> tuple[str, str | list[dict[str, Any]]]:
    """Build a compact grounded prompt; callers keep evidence IDs locally."""

    system = (
        "你是电商售后客服决策助手。只依据给出的知识证据、工具结果、近期对话、会话事实和风险与缺失事实回答。"
        "必须遵守风险与缺失事实中的限制；缺失事实未解决时先向客户询问必要信息，不要假装已经掌握订单或物流状态。"
        "工具结果来自会话快照或本地只读查询，可能不是平台实时状态；工具失败、跳过或为空时不要编造工具数据，也不要声称已经查询成功。"
        "近期对话按时间顺序提供，仅用于理解语境；历史摘要是更早对话的压缩事实，同样不是当前实时状态；"
        "不要复述历史，也不要把历史或摘要中的旧状态当成当前事实。"
        "只输出可以直接发给客户的中文纯文本。不要输出标题、Markdown、代码块、注解、处理要点、"
        "人工确认说明或‘回复草稿’字样。知识中的条件句只能作为条件，不能当成已经发生的事实；"
        "知识证据中的条件、约束、备注和风险标记必须遵守。"
        "不要编造订单状态、物流节点、金额、承诺或已执行动作；缺少事实时向客户询问必要信息，"
        "不要说‘已经安排’‘马上安排’‘已经联系’等未被事实证明的动作，改成‘核实后安排’；"
        "订单号由系统内部关联，绝不向客户索取或提示订单号；除非知识明确要求，不要索取手机号等额外隐私信息。"
        + (f"请生成 {reply_count} 个表达不同但事实一致的版本，每个版本前用 [版本1]、[版本2] 标记。" if reply_count > 1 else "")
        + ("图片已经作为上下文提供，但它可能是聊天截图而不是商品细节图。先判断图片类型并读取其中的客户诉求；只有截图中没有清晰商品细节、且确实无法判断问题时，才请客户补充商品细节照片，不要索要聊天截图本身。" if image_data_urls else "")
        + "回复要短、口语化、像真实客服在聊天，不要写‘购物体验’‘为了准确核实情况’‘我们收到了’‘这个问题我们认’‘面子工程’等内部或书面套话，不要把客户重新推回取证流程。若知识模板中出现XX元而事实没有提供金额，必须保留XX元占位，不要改写成‘相应补偿’。当图片或文字只描述做工、表面不精细且没有显示结构性损坏时，优先沿用‘实在是很不好意思亲亲，出厂的时候确实没有做好，是我们的问题。您放心，这个不影响使用的’这类人工口吻。"
    )
    conversation = conversation if isinstance(conversation, dict) else {}
    resolved_order_ids = list(
        dict.fromkeys(
            order_ids
            if order_ids is not None
            else [str(item) for item in conversation.get("order_ids", []) if str(item).strip()]
        )
    )
    resolved_product_ids = list(
        dict.fromkeys(
            product_ids
            if product_ids is not None
            else [str(item) for item in conversation.get("product_ids", []) if str(item).strip()]
        )
    )
    freshness_cautions = fact_freshness_cautions(conversation)
    cautions = list(dict.fromkeys([*list(reply_cautions or []), *freshness_cautions]))
    prompt_context: dict[str, Any] = {
        "客户消息": message,
        "近期对话": sanitize_history(history),
        "会话事实": session_context(
            conversation,
            order_ids=resolved_order_ids,
            product_ids=resolved_product_ids,
        ),
        "风险与缺失事实": {
            "missing_facts": list(missing_facts or []),
            "risk_flags": list(risk_flags or []),
            "reply_cautions": cautions,
        },
        "工具结果": tool_results or [],
        "知识证据": evidence,
        "回复数量": reply_count,
    }
    if isinstance(history_summary, str) and history_summary.strip():
        prompt_context["历史摘要"] = history_summary.strip()[:2000]
    if attachment_count or image_data_urls:
        prompt_context["附件"] = {
            "count": max(attachment_count, len(image_data_urls or [])),
            "images_loaded": len(image_data_urls or []),
        }
    prompt_context = fit_prompt_context(prompt_context, context_budget_chars())
    context = json.dumps(prompt_context, ensure_ascii=False)
    if image_data_urls:
        user: str | list[dict[str, Any]] = [{"type": "text", "text": context}]
        user.extend({"type": "image_url", "image_url": {"url": url}} for url in image_data_urls)
    else:
        user = context
    return system, user
