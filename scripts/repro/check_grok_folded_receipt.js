#!/usr/bin/env node
// Read-only check for a folded Grok send. Choose the expectation from the pane
// transition, not the receipt. Capture inbox --json *after* any scheduled check.
// No provider is launched; keep the four evidence files outside the repository.
// Exit 0: matched, 1: regression, 2: incomplete or unrelated evidence.
const fs = require("node:fs");
const { createHash } = require("node:crypto");

const [mode, expected, receiptFile, inboxFile, journalFile, historyFile] = process.argv.slice(2);
if (!["idle", "queued"].includes(mode) || !["accepted", "ambiguous"].includes(expected) || !historyFile) {
  console.error("Usage: node check_grok_folded_receipt.js idle|queued accepted|ambiguous send.json inbox.json attempt.jsonl chat_history.jsonl");
  process.exit(2);
}

function read(file, lines = false) {
  try {
    const text = fs.readFileSync(file, "utf8");
    return lines ? text.trim().split("\n").map(line => JSON.parse(line)) : JSON.parse(text);
  } catch {
    console.error("Missing or malformed Grok delivery evidence");
    process.exit(2);
  }
}

const receipt = read(receiptFile);
const id = receipt?.message_id;
const messages = read(inboxFile)?.messages;
const records = Array.isArray(messages) ? messages.filter(row => row?.message_id === id) : [];
const [attempt, ...events] = read(journalFile, true);
if (!id || attempt?.correlation?.business !== id || records.length !== 1 || events.at(-1)?.kind !== "Complete") {
  console.error("Expected one matching inbox record and a completed attempt for this send");
  process.exit(2);
}
const final = records[0].rescue;
if (receipt.rescue === "scheduled" && (!final || final === "scheduled")) {
  console.error("Scheduled rescue has no final outcome yet");
  process.exit(2);
}

// Grok can wrap a user packet in native metadata. Match the full journaled byte
// range ending at its token, not the wrapper or a token in an assistant reply.
const marker = Buffer.from(`[team-agent-token:${id}]`);
function matchesPacket(part) {
  if (part?.type !== "text" || typeof part.text !== "string") return false;
  const bytes = Buffer.from(part.text);
  const at = bytes.lastIndexOf(marker);
  const end = at + marker.length;
  if (!Number.isSafeInteger(attempt.payload_bytes) || attempt.payload_bytes <= marker.length || attempt.payload_bytes > end) return false;
  const payload = bytes.subarray(end - attempt.payload_bytes, end);
  return createHash("sha256").update(payload).digest("hex") === attempt.payload_hash;
}
const turns = read(historyFile, true).filter(row =>
  row?.type === "user" && Array.isArray(row.content) && row.content.some(matchesPacket)
).length;
if (!turns) {
  console.error("No user turn matched the complete journaled payload");
  process.exit(2);
}
const actions = events.filter(event => event?.kind === "ActionResult");
const steps = actions.map(event => event.step);
const floor = events.at(-1).effect;
console.log(JSON.stringify({ mode, expected, turns, steps, floor, accepted: receipt.accepted,
  receipt_rescue: receipt.rescue ?? null, final_rescue: final ?? null }));

const required = mode === "queued" ? "Paste,InitialSubmit,QueueFlush" : "Paste,InitialSubmit";
const delivery = receipt.ok === true && receipt.route === "contract_executor" && receipt.delivery === "physical" && turns === 1 &&
  steps.join(",") === required && actions.every(event => event.outcome === "Confirmed");
const outcome = expected === "accepted"
  ? receipt.accepted === true && floor === "Submitted" && !receipt.rescue && !final
  : receipt.accepted === null && floor === "MayHaveSubmitted" && receipt.rescue === "scheduled" &&
    ["not_needed", "not_needed(consumed)"].includes(final);
process.exitCode = delivery && outcome ? 0 : 1;
