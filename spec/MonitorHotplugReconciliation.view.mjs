export const title = "Komorebi Monitor Hotplug Reconciliation";

export const colors = {
  idle: "blue",
  sleeping: "yellow",
  reconciling: "purple",
  locked: "tan",
  broken: "orange",
};

export function state(v) {
  if (v.is_locked || v.is_suspended) {
    return `Paused (locked=${v.is_locked}, susp=${v.is_suspended})`;
  }
  return `${v.phase}: wm=${JSON.stringify(v.wm_monitors)} foc=${v.focused_idx} rule=${v.rule_mon_idx}`;
}

export function group(v) {
  if (v.is_locked || v.is_suspended) return "locked";
  if (v.phase === "Sleeping3s") return "sleeping";
  if (v.phase === "Reconciling") return "reconciling";
  return "idle";
}

export function step(action) {
  return action || "step";
}
