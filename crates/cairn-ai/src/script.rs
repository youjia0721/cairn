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
import threading
import time
import traceback
import types
import uuid

harness = None
session_id = None
session = None
cfg = {}
echo = os.environ.get("CAIRN_AI_ECHO") == "1"
busy = False
pending_questions = {}
question_lock = threading.Lock()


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
        from importlib.metadata import version
        return version("deepseek-harness-sdk")
    except Exception:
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
        "on_user_question": ask_user,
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
    if busy:
        emit(event="error", message="cannot reconfigure while a turn is running", fatal=False)
        return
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


# DSH's SDK wire only emits a settled `assistant/message` (or `assistant/attempt`)
# with a timed `stream` after the model step completes. Replaying that recorded
# cadence gives the operator progressive, live-updating reasoning instead of a
# single dump at the end of the turn. The caps keep a slow or huge stream from
# holding the bridge hostage.
MAX_STREAM_REPLAY_MS = 6000.0
MAX_CHUNK_PAUSE_MS = 250.0


def pause_chunk(delay_ms, budget):
    ms = min(max(float(delay_ms or 0), 0.0), MAX_CHUNK_PAUSE_MS, budget[0])
    if ms > 0:
        time.sleep(ms / 1000.0)
        budget[0] -= ms


def collect_reasoning(value, out, depth=0):
    """Pull reasoning text from a final assistant message when the provider did
    not expose streamed reasoning chunks. Bounded, so a huge tool result cannot
    stall the bridge."""
    if depth > 6:
        return
    if isinstance(value, dict):
        kind = str(value.get("type") or "")
        text = value.get("text") or value.get("reasoning") or value.get("thinking")
        if ("reasoning" in kind or "thinking" in kind) and isinstance(text, str) and text.strip():
            out.append(text)
        for key, child in value.items():
            if key in ("content", "blocks", "message", "data"):
                collect_reasoning(child, out, depth + 1)
    elif isinstance(value, list):
        for child in value:
            collect_reasoning(child, out, depth + 1)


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


def ask_user(request, cancelled):
    """Park the runtime on a user question until the UI answers it.

    The turn runs on a worker thread, so the stdin loop stays free to read the
    `answer` op. A closed/cancelled turn returns the native dismissal shape.
    """
    rid = request.request_id
    box = {"event": threading.Event(), "answer": None}
    with question_lock:
        pending_questions[rid] = box
    emit(event="question", request_id=rid, questions=request.questions)
    while not box["event"].wait(0.2):
        if cancelled.is_set():
            break
    with question_lock:
        pending_questions.pop(rid, None)
    if cancelled.is_set() or box["answer"] is None:
        return {"cancelled": True}
    return box["answer"]


def handle_answer(message):
    rid = message.get("request_id") or ""
    with question_lock:
        box = pending_questions.get(rid)
    if box is None:
        emit(event="notice", message="answer for an unknown question was ignored")
        return
    box["answer"] = {"answers": message.get("answers") or []}
    box["event"].set()


def handle_prompt(message):
    global busy
    if busy:
        emit(event="error", id=message.get("id"), message="a turn is already running", fatal=False)
        return
    busy = True

    def work():
        global busy
        try:
            run_prompt(message)
        except Exception as exc:
            traceback.print_exc()
            emit(event="error", id=message.get("id"), message="DSH request failed: %s" % exc, fatal=False)
        finally:
            busy = False

    threading.Thread(target=work, name="cairn-ai-turn", daemon=True).start()


def run_prompt(message):
    pid = message.get("id")
    text = message.get("text") or ""
    saw_reasoning = [False]
    replay_budget = [MAX_STREAM_REPLAY_MS]
    emit(event="started", id=pid)

    def emit_stream(stream):
        """Expand a settled `assistant/message` stream in its recorded cadence."""
        if not isinstance(stream, list):
            return
        for entry in stream:
            emit_record(entry)

    def emit_record(record):
        """Accept raw StreamChunks and the timed compact records in
        `assistant/message` / `assistant/attempt` (`text-chunks` /
        `reasoning-chunks` with `dt` gaps in milliseconds)."""
        if not isinstance(record, dict):
            return
        rtype = str(record.get("type") or "")
        if rtype == "chunk":
            emit_record(record.get("chunk"))
            return
        if rtype in ("reasoning-chunks", "thinking-chunks", "text-chunks"):
            texts = record.get("texts")
            if not isinstance(texts, list):
                texts = [record.get("text") or ""]
            dt = record.get("dt") if isinstance(record.get("dt"), list) else []
            reasoning = "reasoning" in rtype or "thinking" in rtype
            for index, piece in enumerate(texts):
                if index > 0 and index - 1 < len(dt):
                    pause_chunk(dt[index - 1], replay_budget)
                if isinstance(piece, str) and piece:
                    if reasoning:
                        saw_reasoning[0] = True
                    emit(event="reasoning" if reasoning else "delta", id=pid, text=piece)
            return
        emit_chunk(record)

    def emit_chunk(chunk):
        if not isinstance(chunk, dict):
            return
        ctype = str(chunk.get("type") or "")
        piece = chunk.get("text") or chunk.get("reasoning") or chunk.get("thinking") or ""
        if not isinstance(piece, str) or not piece:
            return
        if "reasoning" in ctype or "thinking" in ctype:
            saw_reasoning[0] = True
            emit(event="reasoning", id=pid, text=piece)
            return
        if ctype != "text-delta":
            return
        emit(event="delta", id=pid, text=piece)

    if echo:
        emit(event="notice", message="offline echo mode: no model was called")
        echo_tool = (os.environ.get("CAIRN_AI_ECHO_TOOL") or "").strip()
        echo_action = (os.environ.get("CAIRN_AI_ECHO_ACTION") or "").strip()
        if echo_tool and "=== CAIRN TOOL RESULTS ===" not in text:
            # Exercise the read-only tool loop offline: the host must answer
            # this fence with real store data and continue the turn.
            body = (
                "Offline echo\n\n"
                "**Gathering evidence before answering.** The host will run this query:\n\n"
                "```cairn-tool\n%s\n```\n"
            ) % echo_tool
        elif echo_tool:
            body = (
                "Offline echo\n\n"
                "**Tool results received.** The loop closed; this is still offline. "
                "The prompt reached the sidecar with the host's results (%d chars).\n"
            ) % len(text)
            if echo_action:
                body += "\n```cairn-action\n%s\n```" % echo_action
        else:
            body = (
                "Offline echo\n\n"
                "**The DSH bridge is running without a model.** The prompt reached the "
                "sidecar (%d chars). Set an API key and reconfigure to call DeepSeek.\n\n"
                "- **Bold** and *italic* text\n"
                "- Inline `code` and a list item\n"
                "- [A link](https://example.com)\n\n"
                "This is also the shape of a proposed mutation; it is *not* executed:\n\n"
                "```cairn-action\n%s\n```"
            )
            action_json = echo_action or (
                '{"action":"delete","resource":"Pod","namespace":"payments",'
                '"name":"api-7f9c","reason":"demo of the confirmation path"}'
            )
            body = body % (len(text), action_json)
        emit_record(
            {
                "type": "reasoning-chunks",
                "dt": [120],
                "texts": [
                    "Reading the cluster context. Checking the target namespace and whether ",
                    "the write is reversible before proposing anything.\n",
                ],
            }
        )
        if os.environ.get("CAIRN_AI_ECHO_QUESTION") == "1":
            answer = ask_user(
                types.SimpleNamespace(
                    request_id="echo-%s" % pid,
                    questions=[
                        {
                            "id": "namespace",
                            "question": "Which namespace should I use for this write?",
                            "detail": "Echo mode asks this without calling a model.",
                            "options": ["default", "payments", "monitoring"],
                            "allowCustom": True,
                        }
                    ],
                ),
                threading.Event(),
            )
            body += "\n\nEcho answer: `%s`" % json.dumps(answer, ensure_ascii=False)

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
        method = getattr(notification, "method", "") or ""
        if method == "agent/assistant-stream":
            # Live process-local frames when a runtime profile exposes them.
            emit_record(payload.get("chunk") or payload.get("event") or payload)
            return
        if payload.get("sessionId") != session_id:
            return
        event = payload.get("event") or {}
        if not isinstance(event, dict):
            return
        etype = event.get("type")
        data = event.get("data") or {}
        # DSH commits a step's timed stream inside `assistant/message` on
        # success and `assistant/attempt` on failure/abort. Older builds emit
        # `assistant/chunk` per delta. Replay the recorded `dt` cadence so the
        # panel refreshes reasoning and answer text progressively instead of
        # dumping the whole block when the turn settles.
        if etype in ("assistant/message", "assistant/attempt"):
            emit_stream(data.get("stream") if isinstance(data, dict) else None)
        elif etype == "assistant/chunk":
            emit_record(data.get("chunk") if isinstance(data, dict) else None)

    try:
        result = run_turn(ensure_harness(), text, on_stream)
        if not saw_reasoning[0]:
            # Some providers commit reasoning only in `assistant/message`
            # content blocks with no timed stream; show it after the turn
            # rather than pretending there was none.
            fallback = []
            for event in getattr(result, "events", None) or []:
                if isinstance(event, dict) and event.get("type") == "assistant/message":
                    collect_reasoning(event.get("data"), fallback)
            seen = set()
            for piece in fallback:
                if piece not in seen:
                    seen.add(piece)
                    emit(event="reasoning", id=pid, text=piece + "\n")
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
        elif op == "answer":
            handle_answer(message)
        elif op == "shutdown":
            break
        else:
            emit(event="notice", message="unknown op %r" % (op,))
    close_harness()


if __name__ == "__main__":
    main()
"#;
