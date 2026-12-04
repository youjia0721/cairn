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
session = None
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
    if cfg.get("patch"):
        # A provider overlay written by the host: protocol, endpoint and model
        # limits for anything that is not the built-in DeepSeek provider.
        kwargs["patches"] = (cfg["patch"],)
    try:
        max_output = int(cfg.get("max_output_tokens") or 0)
    except (TypeError, ValueError):
        max_output = 0
    if max_output > 0:
        kwargs["max_tokens"] = max_output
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
    global session_id, session, cfg
    close_harness()
    # The next prompt must attach to the persisted session, not reuse a Session
    # object owned by the harness that was just closed.
    session = None
    cfg = dict(message)
    key = (cfg.get("api_key") or "").strip()
    # Clearing the field must actually return to the default. Leaving the old
    # value in the environment would silently keep the previous endpoint.
    base = (cfg.get("base_url") or "").strip()
    if base:
        os.environ["DEEPSEEK_BASE_URL"] = base
    else:
        os.environ.pop("DEEPSEEK_BASE_URL", None)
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


def failure_detail(events):
    """The reason a turn ended without text, as DSH reported it."""
    for event in reversed(events):
        if event.get("type") != "turn/end":
            continue
        reason = (event.get("data") or {}).get("reason") or {}
        if reason.get("kind") != "error":
            return None
        error = reason.get("error") or {}
        detail = error.get("message") or "unknown model error"
        status = error.get("status")
        code = error.get("code")
        if status:
            detail += " (HTTP %s)" % status
        elif code:
            detail += " (%s)" % code
        return detail
    return None


def run_turn(harness, text, on_stream):
    """Run one turn, attaching to the persisted session when it already exists.

    `harness.run(session_id=...)` creates a session. DSH persists sessions under
    the harness home, so after a sidecar restart (configure, cancel, or a crash)
    the same id is already there and the call fails with "already exists". The
    SDK exposes `resume_session` for exactly that case; using `run` again was
    what produced `DSH request failed: session … already exists` on the first
    prompt after every reconfigure.
    """
    global session, session_id
    if session is not None:
        return session.run(text, on_notification=on_stream)
    session = harness.start_session(session_id)
    try:
        return session.run(text, on_notification=on_stream)
    except Exception as exc:
        if "already exists" not in str(exc):
            raise
        session = None
        try:
            session = harness.resume_session(session_id)
            return session.run(text, on_notification=on_stream)
        except Exception:
            # The persisted session is unusable (or still open); a new id is
            # better than failing every prompt until the app restarts.
            session_id = "cairn-" + uuid.uuid4().hex[:12]
            session = harness.start_session(session_id)
            return session.run(text, on_notification=on_stream)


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

    def emit_chunk(chunk):
        if not isinstance(chunk, dict):
            return
        if chunk.get("type") != "text-delta":
            return
        piece = chunk.get("text") or ""
        if piece:
            emit(event="delta", id=pid, text=piece)

    def on_stream(notification):
        payload = getattr(notification, "payload", None) or {}
        if payload.get("sessionId") != session_id:
            return
        event = payload.get("event") or {}
        if not isinstance(event, dict):
            return
        etype = event.get("type")
        data = event.get("data") or {}
        # The runtime wraps a step's stream under `assistant/attempt`; each
        # entry is either a chunk envelope or the chunk itself. Older builds
        # publish a single `assistant/chunk`. Accept both: a streaming panel
        # that silently drops every event is indistinguishable from a hang.
        if etype == "assistant/attempt":
            for entry in data.get("stream") or []:
                if isinstance(entry, dict) and entry.get("type") == "chunk":
                    emit_chunk(entry.get("chunk"))
                else:
                    emit_chunk(entry)
        elif etype == "assistant/chunk":
            emit_chunk(data.get("chunk") if isinstance(data, dict) else None)

    try:
        result = run_turn(ensure_harness(), text, on_stream)
        answer = getattr(result, "final_response", "") or ""
        finish = str(getattr(result, "finish_reason", None) or "completed")
        if not answer.strip():
            # A failed turn returns normally with empty text. Emitting `final`
            # here is what produced a blank assistant bubble in the panel.
            detail = failure_detail(getattr(result, "events", None) or [])
            if not detail:
                detail = "the model returned no text (finish: %s)" % finish
            emit(
                event="error",
                id=pid,
                message="DSH request failed: %s" % detail,
                fatal=False,
            )
            return
        emit(event="final", id=pid, text=answer, finish_reason=finish)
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
