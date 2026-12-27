export const title = "Komorebi Lock Order and Reaper Cache";

export const colors = {
  idle: "blue",
  locked: "purple",
  reaping: "yellow",
  deadlock: "orange",
  clean: "teal",
};

export function state(v) {
  return `hook=${v.hook_pc} rel=${v.reload_pc} u1=${v.unmanaged_cached ? "cached" : "evicted"} batch=${v.reaper_batch.length}`;
}

export function group(v) {
  if (v.hook_pc === "HasFirstLock" && v.reload_pc === "HasFirstLock" && v.owner_obj_name === "Hook" && v.owner_regex === "Reload") {
    return "deadlock";
  }
  if (v.reaper_batch.length > 0) return "reaping";
  if (v.hook_pc !== "Idle" || v.reload_pc !== "Idle") return "locked";
  if (!v.unmanaged_cached) return "clean";
  return "idle";
}

export function step(action) {
  return action || "step";
}
