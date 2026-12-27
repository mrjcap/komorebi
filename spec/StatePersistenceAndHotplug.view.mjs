export const title = "Komorebi State Persistence and Hotplug Composition";

export const colors = {
  steady: "blue",
  dumped: "teal",
  disconnected: "yellow",
  enforced: "purple",
  broken: "orange",
};

export function state(v) {
  return `wm=${JSON.stringify(v.wm_monitors)} cfg=${JSON.stringify(v.live_has_cfg)} rules=${JSON.stringify(v.rule_idx)} chrome=${v.chrome_mon}`;
}

export function group(v) {
  if (!v.live_has_cfg["1"] || !v.live_has_cfg["2"]) return "broken";
  if (v.wm_monitors.length < 2) return "disconnected";
  if (v.dumped_valid) return "dumped";
  if (v.last_event === "EnforceRules") return "enforced";
  return "steady";
}

export function step(action) {
  return action || "step";
}
