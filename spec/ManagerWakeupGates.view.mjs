export const title = "Komorebi Disabled Manager Wakeup Gates";

export const colors = {
  idle: "blue",
  working: "purple",
  restarting: "yellow",
  clean: "teal",
  deadlock: "orange",
};

export function state(v) {
  return `${v.worker_pc}: en=${v.enabled} hint=${v.active_hint} vis=${v.visual_dirty} q=${v.chan_len}`;
}

export function group(v) {
  if (v.worker_pc === "Deadlocked") return "deadlock";
  if (v.worker_pc === "RestartSend") return "restarting";
  if (v.worker_pc === "Idle" && !v.enabled && !v.visual_dirty) return "clean";
  if (v.worker_pc !== "Idle") return "working";
  return "idle";
}

export function step(action) {
  return action || "step";
}
