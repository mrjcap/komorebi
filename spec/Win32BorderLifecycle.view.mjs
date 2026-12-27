export const title = "Komorebi Win32 Non-FIFO Border Lifecycle";

export const colors = {
  created: "teal",
  active: "blue",
  painted: "purple",
  closing: "yellow",
  freed: "tan",
  broken: "orange",
};

export function state(v) {
  return `${v.phase}: vis=${v.ws_visible} paint=${v.painted} defInv=${v.pending_invalidate} mem=${v.mem_alive}`;
}

export function group(v) {
  if (v.uaf_detected || v.stack_free_detected) return "broken";
  if (v.phase === "Freed") return "freed";
  if (v.phase === "Closing") return "closing";
  if (v.painted) return "painted";
  if (v.phase === "Active") return "active";
  return "created";
}

export function step(action) {
  return action || "step";
}
