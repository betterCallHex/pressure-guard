use crate::config::Config;
use crate::system;
use std::collections::HashMap;

const LOOKS_AT_A_NEW_PROCESS: u8 = 3;

#[derive(Default)]
pub struct Newcomers {
    looks_left: HashMap<u32, u8>,
}

impl Newcomers {
    pub fn include_an_agent_to_nice(&mut self, config: &Config) -> bool {
        self.any_match(&system::own_user_pids(), |pid| {
            !system::is_marked_as_agent_work(pid, config) && system::is_agent(pid, config)
        })
    }

    fn any_match(&mut self, alive: &[u32], matches: impl Fn(u32) -> bool) -> bool {
        let looks_left: HashMap<u32, u8> = alive
            .iter()
            .map(|pid| (*pid, self.looks_left.get(pid).copied().unwrap_or(LOOKS_AT_A_NEW_PROCESS)))
            .collect();
        let matched = looks_left.iter().filter(|(pid, left)| **left > 0 && matches(**pid)).count();
        self.looks_left = looks_left.into_iter().map(|(pid, left)| (pid, left.saturating_sub(1))).collect();
        matched > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn a_process_first_seen_before_it_turned_into_an_agent_is_looked_at_again() {
        let mut newcomers = Newcomers::default();
        assert!(!newcomers.any_match(&[7], |_| false), "still its parent's program");
        assert!(newcomers.any_match(&[7], |pid| pid == 7), "an agent by the next beat");
    }

    #[test]
    fn a_process_that_stays_something_else_is_looked_at_three_times_and_then_left_alone() {
        let mut newcomers = Newcomers::default();
        let looked_at = RefCell::new(Vec::new());
        for alive in [&[7][..], &[7, 8], &[7, 8], &[7, 8], &[7, 8]] {
            newcomers.any_match(alive, |pid| {
                looked_at.borrow_mut().push(pid);
                false
            });
        }
        let looks_at = |wanted: u32| looked_at.borrow().iter().filter(|pid| **pid == wanted).count();
        assert_eq!((looks_at(7), looks_at(8)), (3, 3));
    }

    #[test]
    fn an_agent_given_the_pid_of_a_process_that_ended_is_still_found() {
        let mut newcomers = Newcomers::default();
        for _ in 0..5 {
            newcomers.any_match(&[7], |_| false);
        }
        newcomers.any_match(&[], |_| false);
        assert!(newcomers.any_match(&[7], |pid| pid == 7));
    }
}
