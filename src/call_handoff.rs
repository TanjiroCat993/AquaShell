//! Explicit, short-lived transfer of *counted* time; never add the handoff gap.
use std::time::{Duration, Instant};

pub(super) const TTL_MS: u64 = 45_000;
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Key {
    pub exe: String,
    pub pid: u32,
    pub created: u64, // Windows process creation FILETIME, not just a reusable PID
    pub endpoint: String, // c:<positive numeric RPC voice-channel ID>. Never a window handle.
}
impl Key {
    pub fn valid(&self) -> bool {
        matches!(self.exe.as_str(), "discord.exe" | "discordptb.exe" | "discordcanary.exe")
            && self.pid != 0 && self.created != 0 && self.endpoint.split_once(':').is_some_and(|(tag, id)| {
                tag == "c" && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
                    && id.parse::<u64>().is_ok_and(|v| v != 0 && v.to_string() == id)
            })
    }
}
#[derive(Clone)]
pub(super) struct Seed { pub tick: u64, pub elapsed: u64, pub key: Key }
impl Seed {
    pub fn parse(line: &str) -> Option<Self> {
        if line.len() > 200 { return None }
        let fields: Vec<_> = line.split_whitespace().collect();
        let ["v1", tick, elapsed, exe, pid, created, endpoint] = fields.as_slice() else { return None };
        let seed = Self {
            tick: tick.parse().ok()?, elapsed: elapsed.parse().ok()?,
            key: Key { exe: String::from(*exe), pid: pid.parse().ok()?, created: created.parse().ok()?, endpoint: String::from(*endpoint) },
        };
        (seed.key.valid() && seed.tick > 0 && seed.elapsed <= seed.tick/1000).then_some(seed)
    }
    pub fn text(&self) -> String {
        format!("v1 {} {} {} {} {} {}\n", self.tick, self.elapsed, self.key.exe, self.key.pid, self.key.created, self.key.endpoint)
    }
    pub fn fresh(&self, tick: u64) -> bool { tick.checked_sub(self.tick).is_some_and(|d| d <= TTL_MS) }
}
#[derive(Default)]
pub(super) struct Clock {
    pub pending: Option<Seed>,
    // source's epoch, display epoch, last strong identity
    running: Option<(Instant, Instant, Key)>,
}
impl Clock {
    pub fn negative(&mut self, exe: &str) {
        if self.pending.as_ref().is_some_and(|s| s.key.exe == exe) { self.pending = None; }
        if self.running.as_ref().is_some_and(|(_, _, k)| k.exe == exe) { self.running = None; }
    }
    pub fn no_call(&mut self) { self.running = None; }
    pub fn display(&mut self, raw: Instant, now: Instant, tick: u64, proof: Option<&Key>) -> Instant {
        if self.pending.as_ref().is_some_and(|s| !s.key.valid() || !s.fresh(tick)) { self.pending = None; }
        // A window remains alive across calls and channel switches. Only the
        // authenticated RPC channel plus the same Discord process can resume time.
        let Some(channel) = proof.filter(|key| key.valid()) else {
            self.running = None;
            return raw;
        };
        if let Some((old, shown, k)) = &self.running {
            if *old == raw && k == channel { return *shown; }
        }
        let shown = self.pending.take().filter(|s| s.key == *channel)
            .and_then(|s| now.checked_sub(Duration::from_secs(s.elapsed))).unwrap_or(raw);
        self.running = Some((raw, shown, channel.clone()));
        shown
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn key(ep: &str) -> Key { Key { exe: "discord.exe".into(), pid: 7, created: 55, endpoint: ep.into() } }
    fn saved() -> Seed { Seed { tick: 1_000_000, elapsed: 99, key: key("c:10") } }
    fn clock() -> Clock { Clock { pending: Some(saved()), ..Default::default() } }
    #[test] fn handoff_format_time_bounds_and_expiry() {
        let s=saved(); let r=Seed::parse(&s.text()).unwrap(); assert_eq!(r.key,s.key);
        for bad in ["v2 100 1 discord.exe 7 55 c:3","v1 1000 2 discord.exe 7 55 c:1",
            "v1 1000 1 chrome.exe 1 4 c:5", "v1 1000 1 discord.exe 0 4 c:1", "v1 1000 1 discord.exe 7 1 c:0"] { assert!(Seed::parse(bad).is_none()); }
        assert!(s.fresh(s.tick+TTL_MS)); assert!(!s.fresh(s.tick+TTL_MS+1)); assert!(!s.fresh(s.tick-1));
    }
    #[test] fn no_downtime_credit_or_resurrection() {
        let now=Instant::now(); let raw=now; let p=key("c:10"); let mut c=clock();
        let shown=c.display(raw,now,1_025_000,Some(&p));
        assert_eq!(now.duration_since(shown).as_secs(),99);
        assert!(c.pending.is_none());
        let next=now+Duration::from_secs(2);
        assert_eq!(next.duration_since(c.display(raw,next,1_027_000,Some(&p))).as_secs(),101);
        c.negative("discord.exe"); c.no_call();
        assert_eq!(c.display(next,next,1_027_000,Some(&p)),next);
    }
    #[test] fn rejects_other_channel_restart_owner_and_stale_or_negative_seed() {
        let n=Instant::now(); let mut restarted=key("c:10"); restarted.created+=1;
        for (p,t) in [(key("c:11"),1_000_000),(restarted,1_000_000),(key("c:10"),1_055_000)] {
            let mut c=clock(); assert_eq!(c.display(n,n,t,Some(&p)),n);
            assert!(c.pending.is_none());
        }
        let mut c=clock(); c.negative("discord.exe"); assert_eq!(c.display(n,n,1_000_000,Some(&key("c:10"))),n);
    }
    #[test] fn window_only_cannot_resume_even_if_hwnd_pid_and_elapsed_all_match() {
        let n=Instant::now();
        let w=key("w:2");
        assert!(Seed::parse("v1 1000000 99 discord.exe 7 55 w:2").is_none());
        let mut c=clock(); c.pending.as_mut().unwrap().key=w.clone();
        assert_eq!(c.display(n,n,1_000_010,Some(&w)),n);
        assert!(c.pending.is_none());
        assert_eq!(c.display(n,n,1_000_010,Some(&key("c:10"))),n);
        let mut waiting=clock();
        assert_eq!(waiting.display(n,n,1_000_010,None),n);
        let after=n+Duration::from_secs(5);
        assert_eq!(waiting.display(after,after,1_005_010,Some(&key("c:11"))),after);
        assert!(waiting.pending.is_none());
    }
}
