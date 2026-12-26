export const title = "Komorebi Subscriber and UDS Command Protocol";

export const colors = {
  healthy: "blue",
  racing: "yellow",
  fault: "orange",
  clean: "teal",
};

export function state(v) {
  return `pc=${v.notifier_pc} pipe=${v.pipe_state} batch=${v.batch_rem} q=${v.query_outcome}`;
}

export function group(v) {
  if (v.query_outcome === "SilentEmpty") return "fault";
  if (v.notifier_pc === "StaleConnectFailed") return "racing";
  if (v.pipe_state === "None" && v.batch_rem === 0) return "clean";
  return "healthy";
}

export function step(action) {
  return action || "step";
}
