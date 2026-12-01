//! The Python sidecar source. It is written next to the DSH home on first use.
//!
//! Why Python: the DeepSeek Harness SDK is a Python package that launches the
//! native `dsh` runtime and speaks JSON-RPC over stdio. Re-implementing that
//! wire protocol in Rust would be a second, untested client of a moving target.
//! This file is deliberately small: one process, one request at a time, one
//! event per line.

pub const BRIDGE_SCRIPT: &str = r#"
import json
import os
import sys
import time
import traceback
import uuid

harness = None
session_id = None
cfg = {}
echo = os.environ.get("CAIRN_AI_ECHO") == "1"


def emit(**fields):
    sys.stdout.write(json.dumps(fields, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def close_harness():
    global harness
    if harness is not None:
        try:
            harness.close()
        except Exception:
            pass
        harness = None


def sdk_version():
    try:
        import deepseek_harness
        return getattr(deepseek_harness, "__version__", "deepseek-harness-sdk")
    except Exception:
        return "deepseek-harness-sdk"


def ensure_harness():
    global harness
    if echo:
        return None
    if harness is not None:
        return harness
    from deepseek_harness import DeepSeekHarness

    kwargs = {
        "provider": cfg.get("provider") or "deepseek-official",
        "model": cfg.get("model") or "deepseek-v4-flash",
        "dsh_home": os.environ["CAIRN_DSH_HOME"],
        "cwd": os.environ["CAIRN_AI_WORKSPACE"],
    }
    if cfg.get("base_url"):
        kwargs["base_url"] = cfg["base_url"]
    if cfg.get("api_key"):
        kwargs["api_key"] = cfg["api_key"]
    try:
        harness = DeepSeekHarness(**kwargs)
    except TypeError:
        # Older SDK builds only read DEEPSEEK_BASE_URL / DEEPSEEK_API_KEY from
        # the child environment. Do not put the key there unless this fallback
        # is actually needed.
        if cfg.get("base_url"):
            os.environ["DEEPSEEK_BASE_URL"] = cfg["base_url"]
        if cfg.get("api_key"):
            os.environ["DEEPSEEK_API_KEY"] = cfg["api_key"]
        kwargs.pop("base_url", None)
        kwargs.pop("api_key", None)
        harness = DeepSeekHarness(**kwargs)
    return harness


def handle_configure(message):
    global session_id, cfg
    close_harness()
    cfg = dict(message)
    key = (cfg.get("api_key") or "").strip()
    if cfg.get("base_url"):
        os.environ["DEEPSEEK_BASE_URL"] = cfg["base_url"]
    session_id = cfg.get("session_id") or ("cairn-" + uuid.uuid4().hex[:12])

    if echo:
        emit(
            event="ready",
            model="echo (offline)",
            python=sys.version.split()[0],
            sdk="echo",
        )
        emit(event="notice", message="CAIRN_AI_ECHO=1: no model call will be made")
        return
    if not key:
        emit(
            event="error",
            message="No API key. Paste one in the panel, or set DEEPSEEK_API_KEY.",
            fatal=True,
        )
        return
    try:
        ensure_harness()
    except Exception as exc:
        emit(
            event="error",
            message=(
                "The bundled DeepSeek Harness SDK is unavailable (%s). "
                "Reinstall Cairn so runtime/python is complete."
            )
            % exc,
            fatal=True,
        )
        return
    emit(
        event="ready",
        model=cfg.get("model") or "deepseek-v4-flash",
        python=sys.version.split()[0],
        sdk=sdk_version(),
    )


def handle_prompt(message):
    pid = message.get("id")
    text = message.get("text") or ""
    emit(event="started", id=pid)
    if echo:
        emit(event="notice", message="offline echo mode: no model was called")
        body = (
            "**Offline echo** - the DSH bridge is running without a model.\n\n"
            "The prompt reached the sidecar (%d chars). Set an API key and "
            "reconfigure to call DeepSeek.\n\n"
            "This is also the shape of a proposed mutation; it is *not* executed:\n\n"
            "```cairn-action\n"
            '{"action":"delete","resource":"Pod","namespace":"payments",'
            '"name":"api-7f9c","reason":"demo of the confirmation path"}\n'
            "```"
        ) % len(text)
        # Exercise the same delta path as a real model, so the panel's
        # streaming renderer is verifiable without an API key.
        delay = float(os.environ.get("CAIRN_AI_ECHO_DELAY_MS", "0")) / 1000.0
        for offset in range(0, len(body), 12):
            emit(event="delta", id=pid, text=body[offset : offset + 12])
            if delay > 0:
                time.sleep(delay)
        emit(event="final", id=pid, text=body, finish_reason="completed")
        return

    def on_stream(notification):
        payload = getattr(notification, "payload", None) or {}
        if payload.get("sessionId") != session_id:
            return
        event = payload.get("event") or {}
        if not isinstance(event, dict) or event.get("type") != "assistant/chunk":
            return
        data = event.get("data") or {}
        chunk = data.get("chunk") if isinstance(data, dict) else None
        if not isinstance(chunk, dict):
            chunk = data if isinstance(data, dict) else {}
        if chunk.get("type") != "text-delta":
            return
        piece = chunk.get("text") or ""
        if piece:
            emit(event="delta", id=pid, text=piece)

    try:
        result = ensure_harness().run(
            text, session_id=session_id, on_notification=on_stream
        )
        emit(
            event="final",
            id=pid,
            text=getattr(result, "final_response", "") or "",
            finish_reason=str(getattr(result, "finish_reason", None) or "completed"),
        )
    except Exception as exc:
        traceback.print_exc()
        emit(
            event="error",
            id=pid,
            message="DSH request failed: %s" % exc,
            fatal=False,
        )


def main():
    for raw in sys.stdin:
        raw = raw.strip()
        if not raw:
            continue
        try:
            message = json.loads(raw)
        except Exception as exc:
            emit(event="error", message="bad JSON: %s" % exc, fatal=False)
            continue
        op = message.get("op")
        if op == "configure":
            handle_configure(message)
        elif op == "prompt":
            handle_prompt(message)
        elif op == "shutdown":
            break
        else:
            emit(event="notice", message="unknown op %r" % (op,))
    close_harness()


if __name__ == "__main__":
    main()
"#;
