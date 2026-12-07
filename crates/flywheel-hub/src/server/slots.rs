use crate::auth::client_key;
use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

pub const UNAUTH_HEADER_TIMEOUT: Duration = Duration::from_secs(3);
pub const UNAUTH_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
pub const UNAUTH_PER_CLIENT: usize = 8;
const MIN_UNAUTH: usize = 8;
const MAX_UNAUTH: usize = 128;

pub fn unauthenticated_cap(main_cap: usize) -> usize {
    (main_cap / 4).clamp(MIN_UNAUTH, MAX_UNAUTH)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Pending,
    Main,
    Viewer,
    Evicted,
    Closed,
}

#[derive(Debug)]
pub struct Slots {
    main: Arc<Semaphore>,
    pending: Mutex<Pool>,
    pending_cap: usize,
    per_client: usize,
    viewer_cap: usize,
}

#[derive(Debug, Default)]
struct Pool {
    next: u64,
    order: BTreeMap<u64, Arc<Conn>>,
    clients: HashMap<Option<IpAddr>, usize>,
    viewers: HashMap<Option<IpAddr>, usize>,
    viewer_total: usize,
}

#[derive(Debug)]
pub struct Conn {
    state: Mutex<ConnState>,
    pub wake: Notify,
}

#[derive(Debug)]
struct ConnState {
    phase: Phase,
    seq: u64,
    client: Option<IpAddr>,
    head: bool,
    sorted: bool,
    deadline: Instant,
    main: Option<OwnedSemaphorePermit>,
}

impl Conn {
    fn lock(&self) -> MutexGuard<'_, ConnState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn standing(&self) -> (Phase, Instant) {
        let state = self.lock();
        (state.phase, state.deadline)
    }

    pub fn has_head(&self) -> bool {
        self.lock().head
    }

    pub fn is_pending(&self) -> bool {
        self.lock().phase == Phase::Pending
    }
}

impl Pool {
    fn count(&self, key: Option<IpAddr>) -> usize {
        self.clients.get(&key).copied().unwrap_or(0)
    }

    fn add_client(&mut self, key: Option<IpAddr>) {
        *self.clients.entry(key).or_default() += 1;
    }

    fn drop_viewer(&mut self, state: &mut ConnState) {
        if state.phase != Phase::Viewer {
            return;
        }
        self.viewer_total = self.viewer_total.saturating_sub(1);
        if let Some(n) = self.viewers.get_mut(&state.client) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.viewers.remove(&state.client);
            }
        }
        state.phase = Phase::Pending;
    }

    fn drop_client(&mut self, key: Option<IpAddr>) {
        if let Some(n) = self.clients.get_mut(&key) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.clients.remove(&key);
            }
        }
    }

    fn remove(&mut self, state: &ConnState) {
        if self.order.remove(&state.seq).is_some() {
            self.drop_client(state.client);
        }
    }

    fn evict(&mut self, seq: u64) {
        let Some(victim) = self.order.remove(&seq) else {
            return;
        };
        let mut state = victim.lock();
        self.drop_client(state.client);
        state.phase = Phase::Evicted;
        drop(state);
        victim.wake.notify_one();
    }

    fn oldest_silent(&self, key: Option<IpAddr>, skip: u64) -> Option<u64> {
        self.order.iter().find_map(|(&seq, conn)| {
            if seq == skip {
                return None;
            }
            let state = conn.lock();
            (state.client == key && !state.head).then_some(seq)
        })
    }

    fn victim(&self, skip: u64) -> Option<u64> {
        let mut best: Option<((usize, u8), u64)> = None;
        for (&seq, conn) in &self.order {
            if seq == skip {
                continue;
            }
            let (client, class) = {
                let state = conn.lock();
                let class = match (state.head, state.sorted) {
                    (false, _) => 2u8,
                    (true, false) => 1,
                    (true, true) => 0,
                };
                (state.client, class)
            };
            let held = if client.is_some() {
                self.count(client)
            } else {
                1
            };
            let rank = (held, class);
            if best.is_none_or(|(top, _)| rank > top) {
                best = Some((rank, seq));
            }
        }
        best.map(|(_, seq)| seq)
    }

    fn make_room(&mut self, cap: usize, skip: u64) {
        while self.order.len() >= cap.max(1) {
            let Some(seq) = self.victim(skip) else {
                return;
            };
            self.evict(seq);
        }
    }

    fn insert(&mut self, conn: &Arc<Conn>, state: &mut ConnState, key: Option<IpAddr>) {
        self.next += 1;
        state.seq = self.next;
        state.client = key;
        self.order.insert(state.seq, Arc::clone(conn));
        self.add_client(key);
    }
}

impl Slots {
    pub fn new(main_cap: usize, pending_cap: usize, per_client: usize) -> Self {
        Self {
            main: Arc::new(Semaphore::new(main_cap)),
            pending: Mutex::new(Pool::default()),
            pending_cap,
            per_client,
            viewer_cap: pending_cap,
        }
    }

    fn pool(&self) -> MutexGuard<'_, Pool> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn make_room_for(&self, pool: &mut Pool, key: Option<IpAddr>, skip: u64) {
        if key.is_some()
            && pool.count(key) >= self.per_client
            && let Some(seq) = pool.oldest_silent(key, skip)
        {
            pool.evict(seq);
        }
        pool.make_room(self.pending_cap, skip);
    }

    pub fn admit(&self, client: Option<IpAddr>) -> Arc<Conn> {
        let key = client.map(client_key);
        let mut pool = self.pool();
        self.make_room_for(&mut pool, key, 0);
        let conn = Arc::new(Conn {
            state: Mutex::new(ConnState {
                phase: Phase::Pending,
                seq: 0,
                client: None,
                head: false,
                sorted: false,
                deadline: Instant::now() + UNAUTH_HEADER_TIMEOUT,
                main: None,
            }),
            wake: Notify::new(),
        });
        {
            let mut state = conn.lock();
            pool.insert(&conn, &mut state, key);
        }
        conn
    }

    pub fn request_started(&self, conn: &Conn) {
        let mut state = conn.lock();
        state.head = true;
        if state.phase == Phase::Pending {
            state.deadline = Instant::now() + UNAUTH_REQUEST_TIMEOUT;
            drop(state);
            conn.wake.notify_one();
        }
    }

    pub async fn authenticated(&self, conn: &Conn) -> bool {
        {
            let mut pool = self.pool();
            let mut state = conn.lock();
            match state.phase {
                Phase::Main => return true,
                Phase::Closed => return false,
                Phase::Pending => pool.remove(&state),
                Phase::Evicted => state.phase = Phase::Pending,
                Phase::Viewer => {
                    pool.drop_viewer(&mut state);
                    state.deadline = Instant::now() + UNAUTH_REQUEST_TIMEOUT;
                    drop(state);
                    conn.wake.notify_one();
                }
            }
        }
        let Ok(permit) = Arc::clone(&self.main).acquire_owned().await else {
            return false;
        };
        let mut state = conn.lock();
        match state.phase {
            Phase::Pending => {
                state.phase = Phase::Main;
                state.main = Some(permit);
                drop(state);
                conn.wake.notify_one();
                true
            }
            Phase::Main => true,
            Phase::Viewer | Phase::Evicted | Phase::Closed => false,
        }
    }

    pub fn shared(&self, conn: &Conn, client: Option<IpAddr>) -> bool {
        let key = client.map(client_key);
        let mut pool = self.pool();
        let mut state = conn.lock();
        match state.phase {
            Phase::Main => return true,
            Phase::Closed => return false,
            Phase::Viewer if state.client == key => return true,
            Phase::Viewer => pool.drop_viewer(&mut state),
            Phase::Pending | Phase::Evicted => {}
        }
        let held = pool.viewers.get(&key).copied().unwrap_or(0);
        if pool.viewer_total >= self.viewer_cap || (key.is_some() && held >= self.per_client) {
            return false;
        }
        if state.phase == Phase::Pending {
            pool.remove(&state);
        }
        pool.viewer_total += 1;
        *pool.viewers.entry(key).or_default() += 1;
        state.client = key;
        state.phase = Phase::Viewer;
        drop(state);
        conn.wake.notify_one();
        true
    }

    pub fn unauthenticated(&self, conn: &Arc<Conn>, client: Option<IpAddr>) -> bool {
        let key = client.map(client_key);
        let mut pool = self.pool();
        let mut state = conn.lock();
        if state.phase == Phase::Closed {
            return false;
        }
        pool.drop_viewer(&mut state);
        let in_pool = state.phase == Phase::Pending && pool.order.contains_key(&state.seq);
        let others = pool.count(key) - usize::from(in_pool && state.client == key);
        if key.is_some() && others >= self.per_client {
            match pool.oldest_silent(key, state.seq) {
                Some(seq) => pool.evict(seq),
                None => return false,
            }
        }
        match state.phase {
            Phase::Pending if in_pool => {
                pool.drop_client(state.client);
                pool.add_client(key);
                state.client = key;
                state.sorted = true;
                true
            }
            _ => {
                pool.make_room(self.pending_cap, state.seq);
                pool.insert(conn, &mut state, key);
                state.phase = Phase::Pending;
                state.sorted = true;
                state.main = None;
                state.deadline = Instant::now() + UNAUTH_REQUEST_TIMEOUT;
                drop(state);
                conn.wake.notify_one();
                true
            }
        }
    }

    pub fn close_if_pending(&self, conn: &Conn) -> bool {
        let mut pool = self.pool();
        let mut state = conn.lock();
        match state.phase {
            Phase::Main | Phase::Viewer => false,
            Phase::Closed => true,
            Phase::Evicted | Phase::Pending => {
                pool.remove(&state);
                state.phase = Phase::Closed;
                true
            }
        }
    }

    pub fn release(&self, conn: &Conn) {
        let mut pool = self.pool();
        let mut state = conn.lock();
        if state.phase == Phase::Pending {
            pool.remove(&state);
        }
        pool.drop_viewer(&mut state);
        state.phase = Phase::Closed;
        state.main = None;
    }

    #[cfg(test)]
    pub fn pending_len(&self) -> usize {
        self.pool().order.len()
    }

    #[cfg(test)]
    pub fn main_available(&self) -> usize {
        self.main.available_permits()
    }

    #[cfg(test)]
    pub fn viewers_len(&self) -> usize {
        self.pool().viewer_total
    }
}

#[derive(Debug, Clone)]
pub struct Admission {
    slots: Arc<Slots>,
    conn: Arc<Conn>,
}

impl Admission {
    pub fn new(slots: Arc<Slots>, conn: Arc<Conn>) -> Self {
        Self { slots, conn }
    }

    pub async fn authenticated(&self) -> bool {
        self.slots.authenticated(&self.conn).await
    }

    pub fn shared(&self, client: Option<IpAddr>) -> bool {
        self.slots.shared(&self.conn, client)
    }

    pub fn unauthenticated(&self, client: Option<IpAddr>) -> bool {
        self.slots.unauthenticated(&self.conn, client)
    }

    pub fn pending(&self) -> bool {
        self.conn.is_pending()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> Option<IpAddr> {
        Some(s.parse().unwrap())
    }

    #[test]
    fn the_unauthenticated_pool_scales_with_the_main_one_within_bounds() {
        assert_eq!(unauthenticated_cap(16), MIN_UNAUTH);
        assert_eq!(unauthenticated_cap(64), 16);
        assert_eq!(unauthenticated_cap(1024), MAX_UNAUTH);
        assert!(UNAUTH_HEADER_TIMEOUT < super::super::listen::HEADER_READ_TIMEOUT);
        assert!(super::super::BodyBound::PUBLIC.timeout < UNAUTH_REQUEST_TIMEOUT);
    }

    fn with_head(slots: &Slots, client: Option<IpAddr>) -> Arc<Conn> {
        let conn = slots.admit(client);
        slots.request_started(&conn);
        conn
    }

    fn phase(conn: &Conn) -> Phase {
        conn.standing().0
    }

    #[test]
    fn a_client_over_its_share_loses_its_own_silent_connections_never_the_newcomer() {
        let slots = Slots::new(4, 16, 2);
        let a = slots.admit(ip("198.51.100.1"));
        let b = slots.admit(ip("198.51.100.1"));
        let c = slots.admit(ip("198.51.100.1"));
        assert_eq!(phase(&a), Phase::Evicted);
        assert_eq!((phase(&b), phase(&c)), (Phase::Pending, Phase::Pending));
        let other = slots.admit(ip("198.51.100.2"));
        assert_eq!(phase(&other), Phase::Pending);
        let d = slots.admit(ip("2001:db8::1"));
        let _e = slots.admit(ip("2001:db8::2"));
        let _f = slots.admit(ip("2001:db8::3"));
        assert_eq!(phase(&d), Phase::Evicted);
        assert_eq!(slots.pending_len(), 5);
    }

    #[test]
    fn requests_without_a_credential_are_capped_per_client() {
        let slots = Slots::new(4, 16, 2);
        let a = with_head(&slots, ip("198.51.100.1"));
        assert!(slots.unauthenticated(&a, ip("198.51.100.1")));
        let b = with_head(&slots, ip("198.51.100.1"));
        assert!(slots.unauthenticated(&b, ip("198.51.100.1")));
        let c = with_head(&slots, ip("198.51.100.1"));
        assert!(!slots.unauthenticated(&c, ip("198.51.100.1")));
        assert_eq!((phase(&a), phase(&b)), (Phase::Pending, Phase::Pending));
        slots.release(&a);
        slots.release(&c);
        let d = with_head(&slots, ip("198.51.100.1"));
        assert!(slots.unauthenticated(&d, ip("198.51.100.1")));
    }

    #[tokio::test]
    async fn a_flood_from_one_address_never_locks_out_a_credential_from_it() {
        let slots = Slots::new(4, 16, 8);
        let flood: Vec<_> = (0..8).map(|_| slots.admit(ip("198.51.100.1"))).collect();
        for _ in 0..20 {
            let operator = with_head(&slots, ip("198.51.100.1"));
            assert!(slots.authenticated(&operator).await);
            slots.release(&operator);
        }
        drop(flood);
    }

    #[test]
    fn a_full_pool_evicts_from_the_client_holding_the_most() {
        let slots = Slots::new(4, 4, 8);
        let login = with_head(&slots, ip("203.0.113.5"));
        assert!(slots.unauthenticated(&login, ip("203.0.113.5")));
        for _ in 0..50 {
            let churn = with_head(&slots, None);
            assert!(slots.unauthenticated(&churn, ip("198.51.100.66")));
        }
        assert_eq!(phase(&login), Phase::Pending);
        assert_eq!(slots.pending_len(), 4);
    }

    #[test]
    fn silent_connections_go_before_ones_with_a_request() {
        let slots = Slots::new(4, 3, 8);
        let login = with_head(&slots, ip("203.0.113.5"));
        assert!(slots.unauthenticated(&login, ip("203.0.113.5")));
        let silent: Vec<_> = (1..=10u8)
            .map(|n| slots.admit(Some(IpAddr::from([198, 51, 100, n]))))
            .collect();
        assert_eq!(phase(&login), Phase::Pending);
        assert_eq!(
            silent.iter().filter(|c| phase(c) == Phase::Pending).count(),
            2
        );
    }

    #[tokio::test]
    async fn an_authenticating_connection_is_never_evicted() {
        let slots = Arc::new(Slots::new(1, 2, 8));
        let holder = slots.admit(None);
        assert!(slots.authenticated(&holder).await);
        let waiting = with_head(&slots, None);
        let task = {
            let (slots, waiting) = (Arc::clone(&slots), Arc::clone(&waiting));
            tokio::spawn(async move { slots.authenticated(&waiting).await })
        };
        tokio::task::yield_now().await;
        while slots.pending_len() != 0 {
            tokio::task::yield_now().await;
        }
        let _flood: Vec<_> = (0..10).map(|_| slots.admit(None)).collect();
        assert_eq!(phase(&waiting), Phase::Pending);
        slots.release(&holder);
        assert!(task.await.unwrap());
        assert_eq!(phase(&waiting), Phase::Main);
    }

    #[test]
    fn a_full_pool_evicts_its_oldest_among_equals() {
        let slots = Slots::new(4, 3, 8);
        let first = slots.admit(None);
        let second = slots.admit(None);
        let third = slots.admit(None);
        let fourth = slots.admit(None);
        assert_eq!(phase(&first), Phase::Evicted);
        for live in [&second, &third, &fourth] {
            assert_eq!(phase(live), Phase::Pending);
        }
        assert_eq!(slots.pending_len(), 3);
        slots.release(&first);
        assert_eq!(slots.pending_len(), 3);
    }

    #[tokio::test]
    async fn authenticating_moves_a_connection_to_the_main_pool() {
        let slots = Slots::new(2, 2, 1);
        let conn = slots.admit(ip("198.51.100.1"));
        assert!(slots.authenticated(&conn).await);
        assert_eq!(conn.standing().0, Phase::Main);
        assert_eq!(slots.pending_len(), 0);
        assert_eq!(slots.main_available(), 1);
        let others: Vec<_> = (0..4).map(|_| slots.admit(None)).collect();
        assert_eq!(conn.standing().0, Phase::Main);
        assert_eq!(phase(&slots.admit(ip("198.51.100.1"))), Phase::Pending);
        assert!(!slots.close_if_pending(&conn));
        slots.release(&conn);
        assert_eq!(slots.main_available(), 2);
        drop(others);
    }

    #[tokio::test]
    async fn an_evicted_connection_closes_unless_it_authenticates_first() {
        let slots = Slots::new(2, 1, 8);
        let raced = slots.admit(None);
        let _new = slots.admit(None);
        assert_eq!(phase(&raced), Phase::Evicted);
        assert!(slots.authenticated(&raced).await);
        assert_eq!(phase(&raced), Phase::Main);
        assert_eq!(slots.pending_len(), 1);
        let old = slots.admit(None);
        assert_eq!(phase(&_new), Phase::Evicted);
        assert!(slots.unauthenticated(&_new, ip("203.0.113.5")));
        assert_eq!(
            (phase(&_new), phase(&old)),
            (Phase::Pending, Phase::Evicted)
        );
        assert_eq!(slots.pending_len(), 1);
        slots.release(&old);
        assert!(!slots.unauthenticated(&old, None));
        assert!(!slots.authenticated(&old).await);
        assert_eq!(slots.main_available(), 1);
    }

    #[tokio::test]
    async fn an_unauthenticated_request_demotes_and_rekeys() {
        let slots = Slots::new(2, 4, 1);
        let proxied = with_head(&slots, None);
        assert!(slots.unauthenticated(&proxied, ip("203.0.113.9")));
        let again = with_head(&slots, None);
        assert!(!slots.unauthenticated(&again, ip("203.0.113.9")));
        let conn = with_head(&slots, ip("198.51.100.1"));
        assert!(slots.authenticated(&conn).await);
        assert_eq!(slots.main_available(), 1);
        assert!(slots.unauthenticated(&conn, ip("198.51.100.1")));
        assert_eq!(conn.standing().0, Phase::Pending);
        assert_eq!(slots.main_available(), 2);
        assert!(slots.unauthenticated(&again, None));
        assert!(slots.close_if_pending(&again));
        assert!(!slots.unauthenticated(&again, None));
    }

    #[tokio::test]
    async fn share_link_connections_hold_their_own_slots_never_main_ones() {
        let slots = Slots::new(1, 3, 2);
        let a = with_head(&slots, ip("198.51.100.1"));
        let b = with_head(&slots, ip("198.51.100.1"));
        assert!(slots.shared(&a, ip("198.51.100.1")));
        assert!(slots.shared(&b, ip("198.51.100.1")));
        let c = with_head(&slots, ip("198.51.100.1"));
        assert!(!slots.shared(&c, ip("198.51.100.1")), "per-client cap");
        let d = with_head(&slots, ip("198.51.100.2"));
        assert!(slots.shared(&d, ip("198.51.100.2")));
        let e = with_head(&slots, None);
        assert!(!slots.shared(&e, None), "the pool is full");
        assert_eq!((slots.viewers_len(), slots.main_available()), (3, 1));
        assert_eq!(slots.pending_len(), 2);
        assert!(!slots.close_if_pending(&a));
        assert!(slots.authenticated(&e).await);
        assert_eq!(phase(&e), Phase::Main);
        slots.release(&e);
        assert!(slots.authenticated(&d).await);
        assert_eq!(slots.viewers_len(), 2);
        assert!(slots.unauthenticated(&b, ip("198.51.100.1")));
        assert_eq!((phase(&b), slots.viewers_len()), (Phase::Pending, 1));
        slots.release(&a);
        assert_eq!(slots.viewers_len(), 0);
        assert!(slots.shared(&c, ip("198.51.100.1")));
    }
}
