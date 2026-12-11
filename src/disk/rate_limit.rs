use crate::Result;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

// Пункт 2.2 условий API устанавливает предел в запросах за секунду.
// https://yandex.ru/legal/disk_api/ru
const MAX_REQUESTS_PER_SECOND: u32 = 40;
const RECOVERY_INTERVAL: Duration = Duration::from_secs(2);

pub(super) fn for_endpoint(base: &str) -> Arc<RateLimiter> {
    static ENDPOINTS: LazyLock<Mutex<HashMap<String, Arc<RateLimiter>>>> =
        LazyLock::new(Default::default);
    ENDPOINTS
        .lock()
        .unwrap()
        .entry(base.to_owned())
        .or_default()
        .clone()
}

struct Schedule {
    requests_per_second: u32,
    last_start: Option<Instant>,
    pause_since: Instant,
    pause_for: Duration,
    last_adjustment: Instant,
    generation: u64,
}

impl Schedule {
    fn new(now: Instant) -> Self {
        Self {
            requests_per_second: MAX_REQUESTS_PER_SECOND,
            last_start: None,
            pause_since: now,
            pause_for: Duration::ZERO,
            last_adjustment: now,
            generation: 0,
        }
    }

    fn pause_remaining(&self, now: Instant) -> Duration {
        self.pause_for.saturating_sub(now - self.pause_since)
    }

    fn spacing_remaining(&self, now: Instant) -> Duration {
        let interval =
            Duration::from_nanos(1_000_000_000u64.div_ceil(self.requests_per_second.into()));
        self.last_start
            .map_or(Duration::ZERO, |start| interval.saturating_sub(now - start))
    }

    fn throttle(&mut self, now: Instant, generation: u64, delay: Duration) {
        self.pause_for = delay.max(self.pause_remaining(now));
        self.pause_since = now;
        self.last_adjustment = now;
        // Один всплеск запросов может дать сразу несколько запоздалых ответов 429.
        if self.generation == generation {
            self.requests_per_second = (self.requests_per_second / 2).max(1);
            self.generation = self.generation.wrapping_add(1);
        }
    }

    fn succeed(&mut self, now: Instant, generation: u64) {
        if self.generation == generation
            && self.requests_per_second < MAX_REQUESTS_PER_SECOND
            && now - self.last_adjustment >= RECOVERY_INTERVAL
            && self.pause_remaining(now).is_zero()
        {
            self.requests_per_second += 1;
            self.last_adjustment = now;
        }
    }
}

struct Queue {
    schedule: Schedule,
    next_ticket: u64,
    waiting: VecDeque<u64>,
}

enum Admission {
    AwaitTurn,
    Wait(Duration),
    Ready(u64),
}

impl Queue {
    fn admit(&mut self, ticket: u64, now: Instant) -> Admission {
        if self.waiting.front() != Some(&ticket) {
            return Admission::AwaitTurn;
        }
        let wait = self.schedule.spacing_remaining(now);
        if !wait.is_zero() {
            return Admission::Wait(wait);
        }
        self.waiting.pop_front();
        self.schedule.last_start = Some(now);
        Admission::Ready(self.schedule.generation)
    }
}

pub(super) struct RateLimiter {
    queue: Mutex<Queue>,
    changed: Condvar,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self {
            queue: Mutex::new(Queue {
                schedule: Schedule::new(Instant::now()),
                next_ticket: 0,
                waiting: VecDeque::new(),
            }),
            changed: Condvar::new(),
        }
    }
}

impl RateLimiter {
    pub(super) fn acquire(&self, pause_budget: &mut Duration) -> Result<u64> {
        let mut queue = self.queue.lock().unwrap();
        let ticket = queue.next_ticket;
        queue.next_ticket = queue.next_ticket.wrapping_add(1);
        queue.waiting.push_back(ticket);
        loop {
            let now = Instant::now();
            let pause = queue.schedule.pause_remaining(now);
            if pause > *pause_budget {
                queue.waiting.retain(|&other| other != ticket);
                self.changed.notify_all();
                return Err("Disk API HTTP 429: Retry-After exceeds the remaining wait".into());
            }
            if !pause.is_zero() {
                queue = self.changed.wait_timeout(queue, pause).unwrap().0;
                *pause_budget = pause_budget.saturating_sub(now.elapsed().min(pause));
                continue;
            }
            queue = match queue.admit(ticket, now) {
                Admission::AwaitTurn => self.changed.wait(queue).unwrap(),
                Admission::Wait(wait) => self.changed.wait_timeout(queue, wait).unwrap().0,
                Admission::Ready(generation) => {
                    self.changed.notify_all();
                    return Ok(generation);
                }
            };
        }
    }

    pub(super) fn throttle(&self, generation: u64, delay: Duration) {
        let mut queue = self.queue.lock().unwrap();
        queue.schedule.throttle(Instant::now(), generation, delay);
        self.changed.notify_all();
    }

    pub(super) fn succeed(&self, generation: u64) {
        let mut queue = self.queue.lock().unwrap();
        queue.schedule.succeed(Instant::now(), generation);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_requests_and_retries_cannot_overtake_a_waiting_request() {
        let start = Instant::now();
        let mut queue = Queue {
            schedule: Schedule::new(start),
            next_ticket: 3,
            waiting: VecDeque::from([0, 1, 2]),
        };
        assert!(matches!(queue.admit(1, start), Admission::AwaitTurn));
        assert!(matches!(queue.admit(0, start), Admission::Ready(0)));
        assert!(
            matches!(queue.admit(1, start), Admission::Wait(d) if d == Duration::from_millis(25))
        );
        let next = start + Duration::from_millis(25);
        assert!(matches!(queue.admit(2, next), Admission::AwaitTurn));
        assert!(matches!(queue.admit(1, next), Admission::Ready(0)));
        assert!(matches!(
            queue.admit(2, next + Duration::from_millis(25)),
            Admission::Ready(0)
        ));
    }

    #[test]
    fn enforces_the_ceiling_and_adapts_once_per_throttled_generation() {
        let start = Instant::now();
        let mut schedule = Schedule::new(start);
        schedule.last_start = Some(start);
        assert_eq!(schedule.spacing_remaining(start), Duration::from_millis(25));
        let delay = Duration::from_secs(3);
        schedule.throttle(start, 0, delay);
        schedule.throttle(start, 0, Duration::ZERO);
        assert_eq!(schedule.requests_per_second, 20);
        assert_eq!(schedule.spacing_remaining(start), Duration::from_millis(50));
        assert_eq!(schedule.pause_remaining(start), delay);
        schedule.succeed(start + RECOVERY_INTERVAL, 1);
        schedule.succeed(start + delay, 0);
        assert_eq!(schedule.requests_per_second, 20);
        schedule.succeed(start + delay, 1);
        schedule.succeed(start + delay, 1);
        assert_eq!(schedule.requests_per_second, 21);
        for i in 1..=25 {
            schedule.succeed(start + delay + RECOVERY_INTERVAL * i, 1);
        }
        assert_eq!(schedule.requests_per_second, MAX_REQUESTS_PER_SECOND);
    }
}
