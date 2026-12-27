use std::collections::HashMap;
use std::collections::hash_map::Entry;

use super::prefix::AnimationPrefix;

#[derive(Debug, Clone, Copy)]
struct AnimationState {
    pub in_progress: bool,
    pub cancel_idx_counter: usize,
    pub pending_cancel_count: usize,
}

#[derive(Debug)]
pub struct AnimationManager {
    animations: HashMap<String, AnimationState>,
}

impl Default for AnimationManager {
    fn default() -> Self {
        Self::new()
    }
}

impl AnimationManager {
    pub fn new() -> Self {
        Self {
            animations: HashMap::new(),
        }
    }

    pub fn is_cancelled(&self, animation_key: &str) -> bool {
        if let Some(animation_state) = self.animations.get(animation_key) {
            animation_state.pending_cancel_count > 0
        } else {
            false
        }
    }

    pub fn in_progress(&self, animation_key: &str) -> bool {
        if let Some(animation_state) = self.animations.get(animation_key) {
            animation_state.in_progress
        } else {
            false
        }
    }

    pub fn init_cancel(&mut self, animation_key: &str) -> usize {
        if let Some(animation_state) = self.animations.get_mut(animation_key) {
            animation_state.pending_cancel_count += 1;
            animation_state.cancel_idx_counter += 1;

            // return cancel idx
            animation_state.cancel_idx_counter
        } else {
            0
        }
    }

    pub fn latest_cancel_idx(&mut self, animation_key: &str) -> usize {
        if let Some(animation_state) = self.animations.get_mut(animation_key) {
            animation_state.cancel_idx_counter
        } else {
            0
        }
    }

    pub fn end_cancel(&mut self, animation_key: &str) {
        let mut should_remove = false;
        if let Some(animation_state) = self.animations.get_mut(animation_key) {
            animation_state.pending_cancel_count =
                animation_state.pending_cancel_count.saturating_sub(1);
            should_remove =
                !animation_state.in_progress && animation_state.pending_cancel_count == 0;
        }
        if should_remove {
            self.animations.remove(animation_key);
        }
        super::ANIMATION_CONDVAR.notify_all();
    }

    pub fn cancel(&mut self, animation_key: &str) {
        if let Some(animation_state) = self.animations.get_mut(animation_key) {
            animation_state.in_progress = false;
        }
        super::ANIMATION_CONDVAR.notify_all();
    }

    pub fn start(&mut self, animation_key: &str) {
        if let Entry::Vacant(e) = self.animations.entry(animation_key.to_string()) {
            e.insert(AnimationState {
                in_progress: true,
                cancel_idx_counter: 0,
                pending_cancel_count: 0,
            });

            return;
        }

        if let Some(animation_state) = self.animations.get_mut(animation_key) {
            animation_state.in_progress = true;
        }
    }

    pub fn end(&mut self, animation_key: &str) {
        if let Some(animation_state) = self.animations.get_mut(animation_key) {
            animation_state.in_progress = false;

            if animation_state.pending_cancel_count == 0 {
                self.animations.remove(animation_key);
            }
        }
        super::ANIMATION_CONDVAR.notify_all();
    }

    pub fn count_in_progress(&self, animation_key_prefix: AnimationPrefix) -> usize {
        let prefix = animation_key_prefix.to_string();
        self.animations
            .keys()
            .filter(|key| key.starts_with(prefix.as_str()))
            .count()
    }

    pub fn count(&self) -> usize {
        self.animations.len()
    }
}
