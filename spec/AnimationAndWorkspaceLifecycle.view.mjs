export const title = "Komorebi Animation and Workspace Lifecycle";

export const colors = {
  active: "blue",
  cancelling: "yellow",
  settled: "teal",
  fault: "orange",
  modal: "purple",
};

export function state(v) {
  return `anim=${v.anim_entry}/${v.anim_in_progress} c=${v.pending_cancel} pre=${v.preselect_present} mon=${v.monocle_active} max=${v.maximized_active}`;
}

export function group(v) {
  if (v.w_live_lost || v.preselect_has_window || v.pending_cancel === 99) return "fault";
  if (v.cancel_in_flight) return "cancelling";
  if (v.monocle_active || v.maximized_active) return "modal";
  if (!v.anim_entry && !v.stackbar_temp_disabled) return "settled";
  return "active";
}

export function step(action) {
  return action || "step";
}
