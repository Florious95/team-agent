"""The three SSE envelopes. No provider-specific behavior lives in the HTTP handler."""
import json


def event(kind, **data):
    return "event: " + kind + "\ndata: " + json.dumps(dict(type=kind, **data)) + "\n\n"


def chat(model, r):
    def chunk(delta, reason=None):
        return "data: " + json.dumps(dict(
            id="chatcmpl_" + r.call_id, object="chat.completion.chunk", created=1700000000,
            model=model, choices=[dict(index=0, delta=delta, finish_reason=reason)])) + "\n\n"

    delta = dict(role="assistant")
    if r.tool:
        fn = dict(name=r.tool, arguments=json.dumps(r.args))
        delta["tool_calls"] = [dict(index=0, id=r.call_id, type="function", function=fn)]
    else:
        delta["content"] = r.text
    return chunk(delta) + chunk({}, "tool_calls" if r.tool else "stop") + "data: [DONE]\n\n"


def messages(model, r):
    msg = dict(id="msg_" + r.call_id, type="message", role="assistant", model=model, content=[],
               stop_reason=None, stop_sequence=None, usage=dict(input_tokens=10, output_tokens=0))
    if r.tool:
        block = dict(type="tool_use", id=r.call_id, name=r.tool, input={})
        delta = dict(type="input_json_delta", partial_json=json.dumps(r.args))
    else:
        block = dict(type="text", text="")
        delta = dict(type="text_delta", text=r.text)
    return (event("message_start", message=msg)
            + event("content_block_start", index=0, content_block=block)
            + event("content_block_delta", index=0, delta=delta)
            + event("content_block_stop", index=0)
            + event("message_delta", delta=dict(stop_reason="tool_use" if r.tool else "end_turn",
                                                 stop_sequence=None), usage=dict(output_tokens=5))
            + event("message_stop"))


def responses(model, r):
    if r.tool:
        item = dict(id="fc_" + r.call_id, type="function_call", status="completed", name=r.tool,
                    call_id=r.call_id, arguments=json.dumps(r.args))
        if r.namespace:
            item["namespace"] = r.namespace
    else:
        item = dict(id="msg_" + r.call_id, type="message", role="assistant", status="completed",
                    content=[dict(type="output_text", text=r.text, annotations=[])])
    response = dict(id="resp_" + r.call_id, object="response", created_at=1700000000,
                    status="in_progress", model=model, output=[])
    return (event("response.created", sequence_number=0, response=response)
            + event("response.output_item.done", sequence_number=1, output_index=0, item=item)
            + event("response.completed", sequence_number=2, response=dict(
                response, status="completed", output=[item],
                usage=dict(input_tokens=10, output_tokens=5, total_tokens=15))))


def encode(request, reply):
    path = request["path"].partition("?")[0]
    adapter = {"/v1/chat/completions": chat, "/v1/messages": messages, "/v1/responses": responses}
    if not reply.call_id:
        reply.call_id = "call_" + str(request["at_ns"])
    if path not in adapter or not request["body"].get("stream"):
        raise ValueError("unexpected endpoint or non-streaming request")
    return adapter[path](request["body"]["model"], reply).encode()
