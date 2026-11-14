"""Connector discovery endpoint."""

import os
from datetime import UTC, datetime, timedelta
from typing import Any
from uuid import uuid4

from fastapi import APIRouter, HTTPException
from fastapi.responses import RedirectResponse

from cs_agent.connectors.protocols import ConnectorRegistry
from cs_agent.schemas import LoginStatusResponse

router = APIRouter()
registry = ConnectorRegistry()
registry.register_platform_name("pdd")
registry.register_platform_name("qianniu")
registry.register_fact_provider_name("qianniu_orders")
login_manager = None


@router.get("/v1/connectors")
async def connector_status() -> dict[str, list[str]]:
    """Expose configured connector names without leaking credentials."""

    return {
        "platforms": list(registry.platform_names()),
        "fact_providers": list(registry.fact_provider_names()),
    }


@router.get("/v1/debug/qianniu-shot/{login_id}")
async def debug_qianniu_shot(login_id: str, action: str = "") -> dict[str, Any]:
    """Screenshot the login window; action=qr switches to the QR login tab."""

    import base64

    session = (login_manager.sessions if login_manager else {}).get(login_id)
    context = getattr(session, "context", None)
    if context is None:
        raise HTTPException(status_code=404, detail="no live browser context for this login")
    pages = context.pages or []
    if not pages:
        raise HTTPException(status_code=409, detail="browser has no open page")
    page = pages[0]
    action_result = ""
    if action.startswith("click:"):
        _, x_str, y_str = action.split(":", 2)
        await page.mouse.click(float(x_str), float(y_str))
        action_result = f"clicked-{x_str}-{y_str}"
        await page.wait_for_timeout(5000)
    if action == "qr":
        action_result = await page.evaluate(
            "() => {"
            "  const nodes = Array.from(document.querySelectorAll('button, a, div, span, li'));"
            "  const target = nodes.find((el) => (el.textContent || '').trim().startsWith('扫码登录'));"
            "  if (target) { target.click(); return 'clicked'; }"
            "  return 'not-found';"
            "}"
        )
        if action_result == "not-found":
            await page.mouse.click(1225, 277)
            action_result = "clicked-at-1225-277"
    elif action == "messages":
        await page.mouse.click(1117, 33)
        action_result = "clicked-messages"
        await page.wait_for_timeout(4000)
    elif action == "jshunt":
        action_result = await page.evaluate(
            "async () => {"
            "  const urls = performance.getEntriesByType('resource').map((e) => e.name)"
            "    .filter((u) => u.endsWith('.js') || u.includes('.js?'));"
            "  const hits = [];"
            "  for (const u of urls.slice(0, 120)) {"
            "    try {"
            "      const t = await (await fetch(u)).text();"
            "      const m = t.match(/[\"'](mtop\\.[a-zA-Z0-9.]*imba[a-zA-Z0-9.]*)[\"']/g) || [];"
            "      const q = t.match(/[\"'](mtop\\.taobao\\.qianniu\\.[a-zA-Z0-9.]*)[\"']/g) || [];"
            "      const apis = Array.from(new Set(m.concat(q)));"
            "      if (apis.length) hits.push({js: u.slice(-70), apis: apis.slice(0, 30)});"
            "    } catch (e) {}"
            "  }"
            "  return JSON.stringify(hits);"
            "}"
        )
    elif action == "exportcookies":
        cookies = await context.cookies()
        slim = [
            {k: c.get(k) for k in ("name", "value", "domain", "path")}
            for c in cookies
            if c.get("name") in {"unb", "_nk_", "nick", "_m_h5_tk", "_m_h5_tk_enc", "cookie2", "sgcookie", "cna", "tracknick", "lgc", "dnk"}
        ]
        import json as _jsonmod
        import pathlib as _pathlib

        _pathlib.Path("/tmp/qn_sub_cookies.json").write_text(_jsonmod.dumps(cookies, ensure_ascii=False))
        return {"action": _jsonmod.dumps(slim, ensure_ascii=False)}
    elif action == "wsprobe":
        await context.add_init_script(
            "(() => {"
            "  const Orig = window.WebSocket;"
            "  function Patched(url, protocols) {"
            "    const ws = protocols ? new Orig(url, protocols) : new Orig(url);"
            "    try {"
            "      if (url && String(url).includes('msgacs')) {"
            "        window.__accsFrames = window.__accsFrames || [];"
            "        window.__accsFrames.push(['OPEN', String(url).slice(0, 300)]);"
            "        const send = ws.send.bind(ws);"
            "        ws.send = (d) => { window.__accsFrames.push(['SENT', String(d).slice(0, 600)]); return send(d); };"
            "        ws.addEventListener('message', (e) => window.__accsFrames.push(['RECV', String(e.data).slice(0, 600)]));"
            "      }"
            "    } catch (e) {}"
            "    return ws;"
            "  }"
            "  Patched.prototype = Orig.prototype;"
            "  window.WebSocket = Patched;"
            "})();"
        )
        await page.reload(wait_until="domcontentloaded")
        await page.wait_for_timeout(15000)
        action_result = await page.evaluate("() => JSON.stringify((window.__accsFrames || []).slice(0, 30))")
        return {"action": action_result}
    elif action == "mtopprobe":
        action_result = await page.evaluate(
            "() => {"
            "  const cands = [window.mtop, window.lib && window.lib.mtop, window.top && window.top.mtop].filter(Boolean);"
            "  return JSON.stringify(cands.map((f) => ({type: typeof f, hasRequest: typeof f.request, keys: Object.keys(f).slice(0, 10)})));"
            "}"
        )
        return {"action": action_result}
    elif action.startswith("callmtop:"):
        # action=callmtop:<api>|<data_json> — invoke the page's own mtop env.
        rest = action.split(":", 1)[1] if ":" in action else ""
        api_name, _, data_raw = rest.partition("|")
        action_result = await page.evaluate(
            "async ([apiName, dataRaw]) => {"
            "  return await Promise.race(["
            "    new Promise(async (resolve) => {"
            "    let data;"
            "    try { data = JSON.parse(dataRaw); } catch (e) { data = {}; }"
            "    const finish = (r) => resolve(JSON.stringify(r).slice(0, 4000));"
            "    const mtopFn = window.mtop || (window.lib && window.lib.mtop) || window.top.mtop;"
            "    if (!mtopFn) { finish({error: 'no mtop global', keys: Object.keys(window).filter((k) => /mtop|lib/i.test(k)).slice(0, 10)}); return; }"
            "    try {"
            "      mtopFn({api: apiName, v: '1.0', data: data, type: 'originaljsonp', dataType: 'originaljsonp', timeout: 20000},"
            "        (r) => finish({ok: 1, result: r}), (e) => finish({ok: 0, error: String(e).slice(0, 400)}));"
            "    } catch (e) { finish({error: String(e).slice(0, 400)}); }"
            "    }),"
            "    new Promise((resolve) => setTimeout(() => resolve(JSON.stringify({error: 'evaluate-timeout'})), 25000)),"
            "  ]);"
            "}",
            [api_name, data_raw],
        )
        return {"action": action_result}
    elif action == "netlog":
        def _on_ws(ws: Any) -> None:
            def _frame(kind: str) -> Any:
                def _handler(payload: Any) -> None:
                    text = payload if isinstance(payload, str) else str(payload)
                    with open("/tmp/qn_page_ws.log", "a", encoding="utf-8") as handle:
                        handle.write(kind + " " + text[:400].replace("\n", " ") + "\n")
                return _handler
            ws.on("framereceived", _frame("RECV"))
            ws.on("framesent", _frame("SENT"))
            with open("/tmp/qn_page_ws.log", "a", encoding="utf-8") as handle:
                handle.write("WS-OPEN " + str(ws.url)[:200] + "\n")
        page.on("websocket", _on_ws)

        def _on_request(request: Any) -> None:
            url = request.url
            if any(k in url for k in ("mtop.", "im.", "qianniu", "reception", "accs", "msgacs", "dingtalk")):
                with open("/tmp/qn_page_ws.log", "a", encoding="utf-8") as handle:
                    handle.write("REQ " + request.method + " " + url[:1500] + "\n")

        page.on("request", _on_request)
        action_result = "netlog-on"
    elif action.startswith("goto:"):
        target = action.split(":", 1)[1]
        await page.goto(target, wait_until="domcontentloaded")
        action_result = "goto-" + target[:60]
    shot = await page.screenshot(type="png")
    connector = getattr(session, "connector", None)
    shapes = list(getattr(connector, "last_payload_shapes", []) or []) if connector else []
    return {
        "image": "data:image/png;base64," + base64.b64encode(shot).decode("ascii"),
        "action": action_result,
        "payload_shapes": shapes,
    }


@router.get("/v1/debug/qianniu-identity/{login_id}")
async def debug_qianniu_identity(login_id: str) -> dict[str, object]:
    """Show the logged-in Qianniu identity (nick + masked buyer id)."""

    session = (login_manager.sessions if login_manager else {}).get(login_id)
    snapshot = getattr(session, "cookie_snapshot", {}) or {}
    unb = str(snapshot.get("unb") or "")
    nick = str(snapshot.get("_nk_") or "")
    from urllib.parse import unquote as _unquote

    nick_decoded = _unquote(nick) if nick else ""
    return {
        "unb_tail": unb[-4:] if unb else None,
        "unb_len": len(unb),
        "nick": nick_decoded or (nick[:2] + "**" if nick else None),
        "cookie_count": len(snapshot),
    }


_sub_connector_holder: dict[str, Any] = {}


@router.get("/v1/debug/qianniu-subhold/{login_id}")
async def debug_qianniu_subhold(login_id: str) -> dict[str, Any]:
    """Start a persistent sub-account direct-WS connector and keep it running."""

    import json as _json
    import pathlib as _pathlib

    from cs_agent.connectors.qianniu_direct_ws import QianniuDirectWsConnector

    session = (login_manager.sessions if login_manager else {}).get(login_id)
    if session is None:
        raise HTTPException(status_code=404, detail="no such login")
    existing = _sub_connector_holder.get("connector")
    if existing is not None:
        diag = {
            "frames_received": existing.frames_received,
            "payloads_decoded": existing.payloads_decoded,
            "push_events": existing.push_events,
            "lwp_counts": existing.lwp_counts,
        }
        return {"status": "already-running", "diagnostics": diag}
    raw = _json.loads(_pathlib.Path("/tmp/qn_sub_cookies.json").read_text())
    flat: dict[str, str] = {}
    for c in raw:
        name = c.get("name") or ""
        if name:
            flat[name] = c.get("value") or ""
    connector = QianniuDirectWsConnector(
        session.context,
        shop_id="qianniu-sub-direct",
        tenant_id="default",
        initial_cookies=flat,
    )
    await connector.start()
    _sub_connector_holder["connector"] = connector
    return {"status": "started", "own_id": connector._own_id, "own_nick": connector._own_nick}


@router.get("/v1/debug/qianniu-subprobe/{login_id}")
async def debug_qianniu_subprobe(login_id: str) -> dict[str, Any]:
    """Build a one-shot direct-WS connector from the exported cookies and list conversations."""

    import json as _json
    import pathlib as _pathlib

    from cs_agent.connectors.qianniu_direct_ws import QianniuDirectWsConnector, _mid

    session = (login_manager.sessions if login_manager else {}).get(login_id)
    if session is None:
        raise HTTPException(status_code=404, detail="no such login")
    raw = _json.loads(_pathlib.Path("/tmp/qn_sub_cookies.json").read_text())
    flat: dict[str, str] = {}
    for c in raw:
        name = c.get("name") or ""
        if name:
            flat[name] = c.get("value") or ""
    connector = QianniuDirectWsConnector(
        session.context,
        shop_id="qianniu-direct-ws",
        tenant_id="default",
        initial_cookies=flat,
    )
    await connector.start()
    try:
        mid = _mid()
        future = connector._register_pending(mid)
        await connector._send({"lwp": "/r/Conversation/listNewest", "headers": {"mid": mid}, "body": [0, 20]})
        response = await connector._wait_pending(future, 10)
        body = response.get("body") if isinstance(response, dict) else None
        entries = body if isinstance(body, list) else []
        summary = []
        for entry in entries:
            conv = entry.get("singleChatUserConversation") if isinstance(entry, dict) else None
            if not isinstance(conv, dict):
                continue
            last = conv.get("lastMessage") or {}
            message = last.get("message") or {}
            ext = message.get("extension") or {}
            summary.append({
                "modifyTime": conv.get("modifyTime"),
                "sender_tail": str(ext.get("sender_nick") or "")[-16:],
                "receiver_tail": str(ext.get("receiver_nick") or "")[-16:],
                "msgId": str(message.get("messageId") or "")[:22],
            })
        return {
            "own_nick": connector._own_nick,
            "own_id": connector._own_id,
            "count": len(entries),
            "conversations": summary[:20],
        }
    finally:
        await connector.close()


@router.get("/v1/debug/qianniu-listnewest/{login_id}")
async def debug_qianniu_listnewest(login_id: str) -> dict[str, Any]:
    """Probe the PC client's /r/Conversation/listNewest with payload variants."""


    from cs_agent.connectors.qianniu_direct_ws import _mid

    session = (login_manager.sessions if login_manager else {}).get(login_id)
    connector = getattr(session, "connector", None)
    if connector is None:
        raise HTTPException(status_code=404, detail="no live connector for this login")
    variants: list[list[Any]] = [[0, 20], [0, 50]]
    results: list[dict[str, Any]] = []
    for payload in variants:
        try:
            mid = _mid()
            future = connector._register_pending(mid)
            await connector._send({"lwp": "/r/Conversation/listNewest", "headers": {"mid": mid}, "body": payload})
            response = await connector._wait_pending(future, 8)
            body = response.get("body") if isinstance(response, dict) else None
            entries: list[Any] = body if isinstance(body, list) else []
            summary: list[dict[str, Any]] = []
            for entry in entries:
                conv = entry.get("singleChatUserConversation") if isinstance(entry, dict) else None
                if not isinstance(conv, dict):
                    summary.append({"kind": "other", "keys": sorted(entry) if isinstance(entry, dict) else str(type(entry))})
                    continue
                last = conv.get("lastMessage") or {}
                message = last.get("message") or {}
                ext = message.get("extension") or {}
                summary.append({
                    "modifyTime": conv.get("modifyTime"),
                    "conversationId": str(conv.get("conversationId") or conv.get("cid") or "")[:40],
                    "sender_nick_tail": str(ext.get("sender_nick") or "")[-18:],
                    "receiver_nick_tail": str(ext.get("receiver_nick") or "")[-18:],
                    "msgId": str(message.get("messageId") or "")[:24],
                })
            results.append({"payload": payload, "code": response.get("code"), "count": len(entries), "conversations": summary})
        except Exception as exc:
            results.append({"payload": payload, "error": str(exc)[:200]})
    return {"variants": results}


@router.get("/v1/debug/qianniu-mtop/{login_id}")
async def debug_qianniu_mtop(login_id: str, api: str, v: str = "1.0", data: str = "{}", ttid: str = "11320@taobao_WEB_9.9.99") -> dict[str, Any]:
    """Replay an arbitrary mtop GET with the session cookies and signing."""

    import hashlib
    import time as _time
    from urllib.parse import quote as _quote

    import httpx as _httpx

    session = (login_manager.sessions if login_manager else {}).get(login_id)
    cookies = dict(getattr(session, "cookie_snapshot", {}) or {})
    if not cookies:
        raise HTTPException(status_code=404, detail="no cookie snapshot for this login")
    token = str(cookies.get("_m_h5_tk") or "").split("_")[0]
    now = str(int(_time.time() * 1000))
    payload = data
    sign = hashlib.md5((token + "&" + now + "&12574478&" + payload).encode()).hexdigest()
    url = (
        "https://h5api.m.taobao.com/h5/" + api + "/" + v + "/?jsv=2.6.1&appKey=12574478&t=" + now
        + "&sign=" + sign + "&api=" + api + "&v=" + v
        + "&type=originaljsonp&dataType=originaljsonp&timeout=20000&ttid=" + _quote(ttid) + "&callback=mtopjsonpDebug"
        + "&data=" + _quote(payload)
    )
    async with _httpx.AsyncClient(timeout=25) as client:
        response = await client.get(
            url,
            cookies=cookies,
            headers={
                "referer": "https://myseller.taobao.com/",
                "user-agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36",
            },
        )
    return {"status": response.status_code, "body_head": response.text[:2500]}


@router.get("/v1/debug/qianniu-convs/{login_id}")
async def debug_qianniu_convs(login_id: str) -> dict[str, object]:
    """List raw conversation entries (types + last-activity) without content."""

    import time as _time

    from cs_agent.connectors.qianniu_direct_ws import LWP_CONVERSATION_LIST, _mid

    session = (login_manager.sessions if login_manager else {}).get(login_id)
    connector = getattr(session, "connector", None)
    if connector is None or not hasattr(connector, "_send"):
        raise HTTPException(status_code=404, detail="no live qianniu direct-ws connector")
    mid = _mid()
    future = connector._register_pending(mid)
    await connector._send(
        {"lwp": LWP_CONVERSATION_LIST, "headers": {"mid": mid}, "body": [int(_time.time() * 1000), 30]}
    )
    response = await connector._wait_pending(future, connector.http_timeout)
    body = response.get("body") if isinstance(response.get("body"), dict) else {}
    # Experiment: list from epoch — maybe "reception-in-progress" sessions are
    # excluded when anchored at "now".
    midz = _mid()
    futurez = connector._register_pending(midz)
    await connector._send({"lwp": LWP_CONVERSATION_LIST, "headers": {"mid": midz}, "body": [0, 50]})
    responsez = await connector._wait_pending(futurez, connector.http_timeout)
    bodyz = responsez.get("body") if isinstance(responsez.get("body"), dict) else {}
    zero_convs = bodyz.get("userConvs") or []
    zero_latest = ""
    if isinstance(zero_convs, list) and zero_convs:
        first = zero_convs[0] if isinstance(zero_convs[0], dict) else {}
        single = first.get("singleChatUserConversation") if isinstance(first.get("singleChatUserConversation"), dict) else {}
        modify = single.get("modifyTime")
        zero_latest = (
            datetime.fromtimestamp(float(modify) / 1000, UTC).strftime("%m-%d %H:%M:%S")
            if isinstance(modify, (int, float)) and modify > 10**11
            else str(modify)
        )
    zero_shape = {
        "code": responsez.get("code") if isinstance(responsez, dict) else None,
        "body_keys": sorted(bodyz.keys()) if isinstance(bodyz, dict) else [],
        "count": len(zero_convs) if isinstance(zero_convs, list) else 0,
        "latest_modify": zero_latest,
    }
    # Probe the non-paginated conversation route as well: the paginated one
    # may hide brand-new sessions behind server-side indexing.
    mid2 = _mid()
    future2 = connector._register_pending(mid2)
    await connector._send({"lwp": "/r/Conversation/listConversation", "headers": {"mid": mid2}, "body": []})
    raw2 = await connector._wait_pending(future2, connector.http_timeout)
    body2 = raw2.get("body") if isinstance(raw2.get("body"), dict) else {}
    alt_convs = body2.get("userConvs") or body2.get("conversations") or []
    alt_count = len(alt_convs) if isinstance(alt_convs, list) else 0
    alt_shape = {
        "code": raw2.get("code") if isinstance(raw2, dict) else None,
        "body_keys": sorted(body2.keys()) if isinstance(body2, dict) else [],
        "top_keys": sorted(raw2.keys()) if isinstance(raw2, dict) else [],
    }
    entries: list[dict[str, object]] = []
    for conv in body.get("userConvs") or []:
        if not isinstance(conv, dict):
            continue
        kinds = [key for key in conv]
        single = conv.get("singleChatUserConversation") if isinstance(conv.get("singleChatUserConversation"), dict) else {}
        info = single.get("singleChatConversation") if isinstance(single.get("singleChatConversation"), dict) else {}
        last_message = single.get("lastMessage") if isinstance(single.get("lastMessage"), dict) else {}
        last = last_message.get("message") if isinstance(last_message.get("message"), dict) else {}
        modify = single.get("modifyTime")
        modify_iso = (
            datetime.fromtimestamp(float(modify) / 1000, UTC).strftime("%m-%d %H:%M:%S")
            if isinstance(modify, (int, float)) and modify > 10**11
            else str(modify)
        )
        entries.append(
            {
                "kinds": kinds,
                "cid_tail": str(info.get("cid") or last.get("cid") or "")[-12:],
                "modify": modify_iso,
                "last_ct": (last.get("content") or {}).get("contentType") if isinstance(last.get("content"), dict) else None,
            }
        )
    entries.sort(key=lambda item: str(item.get("modify")), reverse=True)
    return {"count": len(entries), "alt_list_count": alt_count, "alt_shape": alt_shape, "zero_shape": zero_shape, "conversations": entries[:25]}


@router.get("/v1/debug/qianniu-sendtest/{login_id}")
async def debug_qianniu_sendtest(login_id: str) -> dict[str, object]:
    """Send a self-addressed test message to verify the full send/receive loop."""

    import time as _time
    from uuid import uuid4 as _uuid4

    from cs_agent.connectors.qianniu_direct_ws import _mid

    session = (login_manager.sessions if login_manager else {}).get(login_id)
    connector = getattr(session, "connector", None)
    if connector is None or not hasattr(connector, "_send"):
        raise HTTPException(status_code=404, detail="no live qianniu direct-ws connector")
    own_id = str(getattr(connector, "_own_id", "") or "")
    own_nick = str(getattr(connector, "_own_nick", "") or "seller")
    if not own_id:
        raise HTTPException(status_code=409, detail="connector has no own id yet")
    convs = await connector.list_conversations(limit=5)
    cid = convs[0]["cid"] if convs else f"{own_id}@cntaobao"
    text = f"cs-agent loop test {_time.strftime('%H:%M:%S')}"
    mid = _mid()
    future = connector._register_pending(mid)
    await connector._send(
        {
            "lwp": "/r/MessageSend/sendByReceiverScope",
            "headers": {"mid": mid},
            "body": [
                {
                    "cid": cid,
                    "uuid": str(_uuid4()),
                    "conversationType": 1,
                    "redPointPolicy": 0,
                    "extension": {"senderBizDomain": "taobao", "receiverBizDomain": "taobao", "sender_nick": own_nick},
                    "content": {
                        "contentType": 1,
                        "text": {"extension": {"sender_nick": own_nick}, "content": text},
                    },
                    "ctx": {"senderBizDomain": "taobao", "receiverBizDomain": "taobao"},
                },
                {"actualReceivers": [f"{own_id}@cntaobao", f"{own_id}@cntaobao"]},
            ],
        }
    )
    response = await connector._wait_pending(future, connector.http_timeout)
    code = response.get("code") if isinstance(response, dict) else None
    return {"sent": True, "code": code, "cid_tail": str(cid)[-12:], "text": text}


@router.get("/v1/debug/qianniu-pull/{login_id}")
async def debug_qianniu_pull(login_id: str) -> dict[str, object]:
    """Profile the pull pipeline of a live direct-ws connector.

    Returns only counters and timestamps so buyer content never reaches the
    console or logs.
    """

    from collections import Counter

    from cs_agent.connectors.qianniu_direct_ws import normalize_history_body

    session = (login_manager.sessions if login_manager else {}).get(login_id)
    connector = getattr(session, "connector", None)
    if connector is None or not hasattr(connector, "list_conversations"):
        raise HTTPException(status_code=404, detail="no live qianniu direct-ws connector for this login")
    conversations = await connector.list_conversations(limit=30)
    stats: Counter[str] = Counter()
    recent: list[dict[str, object]] = []
    now_ms = datetime.now(UTC).timestamp() * 1000
    for conv in conversations[:21]:
        cid = conv.get("cid")
        try:
            body = await connector.list_user_messages(str(cid))
        except Exception:  # noqa: BLE001 - diagnostics must survive per-conversation failures
            stats["list_failed"] += 1
            continue
        items = body.get("userMessageModels") or []
        stats["items_total"] += len(items)
        for item in items:
            if not isinstance(item, dict):
                continue
            message = item.get("message") if isinstance(item.get("message"), dict) else {}
            content = message.get("content") if isinstance(message.get("content"), dict) else {}
            sender = message.get("sender") if isinstance(message.get("sender"), dict) else {}
            stats[f"ct_{content.get('contentType')}"] += 1
            stats["uid_present"] += 1 if sender.get("uid") else 0
            ts = message.get("createAt") or message.get("time") or message.get("timestamp") or 0
            ts_ms = float(ts) * 1000 if isinstance(ts, (int, float)) and ts < 10**11 else float(ts)
            stats["ts_ms"] += 1 if isinstance(ts, (int, float)) and ts >= 10**11 else 0
            stats["ts_s"] += 1 if isinstance(ts, (int, float)) and 10**9 < ts < 10**11 else 0
            if isinstance(ts, (int, float)) and ts > 0 and now_ms - ts_ms < 6 * 3600 * 1000:
                stats["within_6h"] += 1
                recent.append({"cid_tail": str(cid)[-10:], "ct": content.get("contentType"), "uid": bool(sender.get("uid")), "age_min": round((now_ms - ts_ms) / 60000, 1), "ts_kind": "ms" if ts >= 10**11 else "s"})
        records = normalize_history_body(body, str(cid))
        stats["records_out"] += len(records)
    return {
        "conversations": len(conversations),
        "stats": dict(stats),
        "recent_count": len(recent),
        "recent": recent[:8],
    }


@router.get("/v1/connectors/qianniu/openapi/status")
async def qianniu_openapi_status() -> dict[str, object]:
    """Expose safe OAuth/TOP configuration state without returning secrets."""

    from cs_agent.connectors.taobao_top import TOP_ENDPOINT, TaobaoTopCredentials
    from cs_agent.main import runtime

    credentials = TaobaoTopCredentials.from_env(runtime.store)
    return {
        "configured": bool(credentials and credentials.configured),
        "authorized": bool(credentials and credentials.authorized),
        "transport": os.getenv("CS_AGENT_QIANNIU_TRANSPORT", "auto"),
        "endpoint": credentials.endpoint if credentials else TOP_ENDPOINT,
        "oauth_user_nick": runtime.store.get_setting("qianniu.oauth.user_nick", "") or None,
        "oauth_expires_at": runtime.store.get_setting("qianniu.oauth.expires_at", "") or None,
    }


@router.get("/v1/connectors/qianniu/oauth/authorize")
async def qianniu_oauth_authorize() -> dict[str, str]:
    """Create a one-time OAuth authorization URL for the configured callback."""

    from cs_agent.connectors.taobao_top import build_oauth_authorize_url
    from cs_agent.main import runtime

    client_id = os.getenv("CS_AGENT_QIANNIU_APP_KEY") or os.getenv("CS_AGENT_TAOBAO_APP_KEY")
    redirect_uri = os.getenv("CS_AGENT_QIANNIU_REDIRECT_URI")
    if not client_id or not redirect_uri:
        raise HTTPException(status_code=503, detail="请先配置千牛 AppKey 和 CS_AGENT_QIANNIU_REDIRECT_URI")
    state = f"oauth_{uuid4().hex}"
    runtime.store.set_setting("qianniu.oauth.state", state)
    runtime.store.set_setting("qianniu.oauth.redirect_uri", redirect_uri)
    return {"authorize_url": build_oauth_authorize_url(client_id, redirect_uri, state), "state": state}


@router.get("/v1/connectors/qianniu/oauth/callback", response_model=None)
async def qianniu_oauth_callback(code: str = "", state: str = "") -> dict[str, object] | RedirectResponse:
    """Exchange the OAuth code and persist only the local session metadata."""

    from cs_agent.connectors.taobao_top import TaobaoOAuthClient, TopApiError
    from cs_agent.main import runtime

    expected_state = runtime.store.get_setting("qianniu.oauth.state", "") or ""
    redirect_uri = runtime.store.get_setting("qianniu.oauth.redirect_uri", "") or os.getenv(
        "CS_AGENT_QIANNIU_REDIRECT_URI", ""
    )
    client_id = os.getenv("CS_AGENT_QIANNIU_APP_KEY") or os.getenv("CS_AGENT_TAOBAO_APP_KEY")
    client_secret = os.getenv("CS_AGENT_QIANNIU_APP_SECRET") or os.getenv("CS_AGENT_TAOBAO_APP_SECRET")
    if not code or not state or state != expected_state:
        raise HTTPException(status_code=400, detail="OAuth state 或 code 无效")
    if not client_id or not client_secret or not redirect_uri:
        raise HTTPException(status_code=503, detail="OAuth 配置不完整")
    oauth_client = TaobaoOAuthClient()
    try:
        token = await oauth_client.exchange_code(
            code=code,
            client_id=client_id,
            client_secret=client_secret,
            redirect_uri=redirect_uri,
        )
    except TopApiError as exc:
        raise HTTPException(status_code=502, detail=str(exc)) from exc
    finally:
        await oauth_client.close()
    runtime.store.set_setting("qianniu.oauth.session", token.access_token)
    runtime.store.set_setting("qianniu.oauth.user_nick", token.taobao_user_nick)
    runtime.store.set_setting(
        "qianniu.oauth.expires_at",
        (datetime.now(UTC) + timedelta(seconds=token.expires_in)).isoformat() if token.expires_in else "",
    )
    runtime.store.set_setting("qianniu.oauth.state", "")
    return_url = os.getenv("CS_AGENT_QIANNIU_OAUTH_RETURN_URL", "http://127.0.0.1:8765/")
    if return_url:
        separator = "&" if "?" in return_url else "?"
        return RedirectResponse(f"{return_url}{separator}qianniu_oauth=success", status_code=303)
    return {
        "authorized": True,
        "user_nick": token.taobao_user_nick or None,
        "expires_at": runtime.store.get_setting("qianniu.oauth.expires_at", "") or None,
    }


@router.post("/v1/connectors/qianniu/openapi/connect", response_model=LoginStatusResponse)
async def connect_qianniu_openapi() -> LoginStatusResponse:
    """Start an official API polling session without opening a browser."""

    from cs_agent.connectors.login import BrowserLoginManager, LoginSession
    from cs_agent.connectors.taobao_top import TaobaoTopCredentials
    from cs_agent.main import runtime

    global login_manager
    credentials = TaobaoTopCredentials.from_env(runtime.store)
    if credentials is None or not credentials.authorized:
        raise HTTPException(status_code=503, detail="请先完成千牛 OAuth 授权")
    if login_manager is None:
        login_manager = BrowserLoginManager(runtime.profile_root, runtime.store)
    login_id = f"api_{uuid4().hex[:16]}"
    session = LoginSession(
        login_id=login_id,
        platform="qianniu",
        profile_directory=runtime.profile_root / "qianniu",
        status="logged_in_candidate",
        current_url="https://eco.taobao.com/router/rest",
        last_checked_at=datetime.now(UTC).isoformat(),
        transport="api",
    )
    login_manager.sessions[login_id] = session
    session = await login_manager.connect(login_id)
    if session.connector is not None and hasattr(session.connector, "order_facts"):
        registry.register_fact_provider(session.connector.order_facts)
    return LoginStatusResponse(**session.public())


@router.post("/v1/connectors/{platform}/login/start", response_model=LoginStatusResponse)
async def start_login(platform: str, transport: str = "browser") -> LoginStatusResponse:
    """Open a visible persistent browser for manual platform login."""

    from cs_agent.connectors.login import BrowserLoginManager
    from cs_agent.main import runtime

    global login_manager
    if login_manager is None:
        login_manager = BrowserLoginManager(runtime.profile_root, runtime.store)
    try:
        session = await login_manager.start(platform, transport=transport)
    except ValueError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc
    return LoginStatusResponse(**session.public())


@router.get("/v1/connectors/{platform}/login/{login_id}", response_model=LoginStatusResponse)
async def login_status(platform: str, login_id: str) -> LoginStatusResponse:
    """Return a safe status view for a manual browser login."""

    if login_manager is None:
        return LoginStatusResponse(
            login_id=login_id,
            platform=platform,
            status="not_found",
            current_url="",
            created_at="",
            last_checked_at="",
            error=None,
            capture_status="not_started",
        )
    try:
        session = await login_manager.status(login_id)
    except KeyError:
        return LoginStatusResponse(
            login_id=login_id,
            platform=platform,
            status="not_found",
            current_url="",
            created_at="",
            last_checked_at="",
            error=None,
            capture_status="not_started",
        )
    return LoginStatusResponse(**session.public())


@router.post("/v1/connectors/{platform}/login/{login_id}/connect", response_model=LoginStatusResponse)
async def connect_login(platform: str, login_id: str) -> LoginStatusResponse:
    """Start event capture for a logged-in connector."""

    if login_manager is None:
        return LoginStatusResponse(
            login_id=login_id,
            platform=platform,
            status="not_found",
            current_url="",
            created_at="",
            last_checked_at="",
            error=None,
        )
    try:
        session = await login_manager.connect(login_id)
    except KeyError:
        return LoginStatusResponse(
            login_id=login_id,
            platform=platform,
            status="not_found",
            current_url="",
            created_at="",
            last_checked_at="",
            error=None,
        )
    if session.connector is not None and hasattr(session.connector, "order_facts"):
        registry.register_fact_provider(session.connector.order_facts)
    return LoginStatusResponse(**session.public())


@router.post("/v1/connectors/{platform}/login/{login_id}/close")
async def close_login(platform: str, login_id: str) -> dict[str, str]:
    """Close a browser session while retaining its local login profile."""

    if login_manager is None:
        return {"status": "not_found"}
    try:
        await login_manager.close(login_id)
    except KeyError:
        return {"status": "not_found"}
    return {"status": "closed", "platform": platform, "login_id": login_id}
