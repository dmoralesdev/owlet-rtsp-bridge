//! Opt-in room telemetry over the existing AV session. No media bytes or secrets.
use crate::av::{ioctrl::{Ack, USER}, packet::{Sender, take}};
use crate::put16;
use std::time::Duration;

pub const REQUEST: u32 = 0x3c0;
pub const RESPONSE: u32 = 0x3c1;
const INTERVAL: Duration = Duration::from_secs(5);
const DEADLINE: Duration = Duration::from_secs(2);
const RESPONSE_DEADLINE: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq)]
pub struct Reading {
    pub temperature: Option<i32>,
    pub humidity: Option<i32>,
}
impl Reading {
    pub fn decode(body: &[u8]) -> Option<Self> {
        // The complete base structure also contains noise and brightness.
        if body.len() < 16 { return None; }
        let t = i32::from_le_bytes(body[0..4].try_into().ok()?);
        let h = i32::from_le_bytes(body[4..8].try_into().ok()?);
        Some(Self {
            temperature: (-20..=60).contains(&t).then_some(t),
            humidity: (0..=100).contains(&h).then_some(h),
        })
    }
    pub fn event(&self) -> String {
        fn value(n: Option<i32>) -> String { n.map_or("null".into(), |n| n.to_string()) }
        format!("owlet-sensor {{\"temperature\":{},\"humidity\":{}}}",
            value(self.temperature), value(self.humidity))
    }
}

struct Pending {
    packets: Vec<Vec<u8>>,
    last: u16,
    sent_at: Duration,
    retry_at: Duration,
    acked: bool,
    resume_at: Option<Duration>,
}
pub(crate) struct Poller {
    pending: Option<Pending>,
    due: Duration,
    backoff: Duration,
    disabled: bool,
    began: Option<Duration>,
    last_response: Option<Duration>,
    requests: u64,
    retries: u64,
    ack_timeouts: u64,
    reply_timeouts: u64,
}
impl Default for Poller {
    fn default() -> Self {
        Self { pending: None, due: Duration::ZERO, backoff: INTERVAL, disabled: false,
            began: None, last_response: None, requests: 0, retries: 0, ack_timeouts: 0, reply_timeouts: 0 }
    }
}
impl Poller {
    pub fn failure(&self, now: Duration, limit: Duration, control_gaps: u64) -> Option<String> {
        let progress = self.last_response.or(self.began)?;
        if limit.is_zero() || now.saturating_sub(progress) < limit { return None; }
        Some(format!("sensor response timeout: requests={}, retries={}, ack_timeouts={}, reply_timeouts={}, control_gaps={}",
            self.requests, self.retries, self.ack_timeouts, self.reply_timeouts, control_gaps))
    }
    pub fn packets(&mut self, now: Duration, tx: &mut Sender) -> Vec<Vec<u8>> {
        if self.disabled { return vec![]; }
        if let Some(p) = &mut self.pending {
            if p.acked {
                // Delivery ACKs and application replies are different events.
                // Keep the request long enough for a delayed reply to arrive.
                if now.saturating_sub(p.sent_at) < RESPONSE_DEADLINE { return vec![]; }
                self.reply_timeouts = self.reply_timeouts.saturating_add(1);
                self.pending = None;
                self.backoff = (self.backoff * 2).min(Duration::from_secs(60));
                self.due = now + self.backoff;
                return vec![];
            }
            if let Some(resume) = p.resume_at {
                if now < resume { return vec![]; }
                // Resume the SAME request: never skip an unacknowledged IO frame.
                p.resume_at = None;
                p.sent_at = now;
                p.retry_at = now;
            }
            if now.saturating_sub(p.sent_at) >= DEADLINE {
                self.ack_timeouts = self.ack_timeouts.saturating_add(1);
                self.backoff = (self.backoff * 2).min(Duration::from_secs(60));
                self.due = now + self.backoff;
                p.resume_at = Some(self.due);
                return vec![];
            }
            if !p.acked && now >= p.retry_at {
                p.retry_at = now + Duration::from_millis(500);
                self.retries = self.retries.saturating_add(1);
                for packet in &mut p.packets { put16(packet, 4, take(&mut tx.seq)); }
                return p.packets.clone();
            }
            return vec![];
        }
        if now < self.due { return vec![]; }
        let Ok(packets) = tx.control(USER, REQUEST, &[0; 4]) else {
            self.disabled = true;
            return vec![];
        };
        self.began.get_or_insert(now);
        self.requests = self.requests.saturating_add(1);
        self.pending = Some(Pending {
            packets: packets.clone(), last: tx.io_packet.wrapping_sub(1),
            sent_at: now, retry_at: now + Duration::from_millis(500), acked: false,
            resume_at: None,
        });
        packets
    }
    pub fn acknowledge(&mut self, packet: &[u8]) {
        if let Some(p) = &mut self.pending {
            p.acked |= Ack::acknowledges(packet, p.last);
        }
    }
    pub fn receive(&mut self, subtype: u8, kind: u32, body: &[u8], now: Duration) -> Option<Reading> {
        let p = self.pending.as_mut()?;
        if subtype != USER || kind != RESPONSE
            || now.saturating_sub(p.sent_at) >= RESPONSE_DEADLINE {
            return None;
        }
        let reading = Reading::decode(body)?;
        self.last_response = Some(now);
        // The response proves the camera accepted the request even if its ACK was lost.
        self.pending = None;
        self.backoff = INTERVAL;
        self.due = now + INTERVAL;
        Some(reading)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::av::{ioctrl::INNER, packet::Fragment};
    fn body(t: i32, h: i32) -> Vec<u8> {
        [t.to_le_bytes(), h.to_le_bytes(), [0;4], [0;4]].concat()
    }
    #[test]
    fn decoder_and_invalid_fields() {
        assert_eq!(Reading::decode(&body(22,45)), Some(Reading { temperature:Some(22),humidity:Some(45) }));
        assert_eq!(Reading::decode(&body(255,45)).unwrap().temperature, None);
        assert_eq!(Reading::decode(&body(-5,255)).unwrap().humidity, None);
        assert_eq!(Reading::decode(&body(-20,0)).unwrap().humidity, Some(0));
        assert!(Reading::decode(&[0;15]).is_none());
        assert_eq!(Reading::decode(&body(255,255)).unwrap().event(), "owlet-sensor {\"temperature\":null,\"humidity\":null}");
    }
    #[test]
    fn lost_requests_resume_without_skipping_io_sequence() {
        let mut p = Poller::default(); let mut tx = Sender::default();
        let first = p.packets(Duration::ZERO, &mut tx);
        let retry = p.packets(Duration::from_millis(500), &mut tx);
        let a = Fragment::parse(&first[0]).unwrap(); let b = Fragment::parse(&retry[0]).unwrap();
        assert_eq!((a.frame,a.number,a.bytes),(b.frame,b.number,b.bytes));
        assert_ne!(&first[0][4..6], &retry[0][4..6]);
        assert!(p.packets(DEADLINE, &mut tx).is_empty());
        assert!(p.packets(Duration::from_secs(11), &mut tx).is_empty());
        let resumed = p.packets(Duration::from_secs(12), &mut tx);
        let c = Fragment::parse(&resumed[0]).unwrap();
        assert_eq!((a.frame,a.number,a.bytes),(c.frame,c.number,c.bytes));
        assert_eq!(tx.io_frame,1);
        assert!(p.receive(USER,RESPONSE,&body(22,45),Duration::from_secs(12)).is_some());
        assert!(!p.packets(Duration::from_secs(17),&mut tx).is_empty());
        assert_eq!(tx.io_frame,2);
    }
    #[test]
    fn repeated_loss_has_capped_backoff_and_bounded_pending_data() {
        let mut p=Poller::default(); let mut tx=Sender::default();
        let first=p.packets(Duration::ZERO,&mut tx);
        let mut attempt=Duration::ZERO;
        for wait in [10,20,40,60,60,60] {
            assert!(p.packets(attempt+DEADLINE,&mut tx).is_empty());
            attempt += DEADLINE + Duration::from_secs(wait);
            assert!(p.packets(attempt-Duration::from_millis(1),&mut tx).is_empty());
            let retry=p.packets(attempt,&mut tx);
            assert_eq!(retry.len(),1);
            // Only the outer packet sequence changes during a retransmission.
            assert_eq!(&first[0][8..],&retry[0][8..]);
            assert_eq!(tx.io_frame,1);
            assert_eq!(tx.io_packet,1);
        }
        assert!(p.receive(USER,RESPONSE,&body(23,46),attempt).is_some());
    }
    #[test]
    fn late_ack_allows_next_request_without_replaying_accepted_frame() {
        let mut p=Poller::default(); let mut tx=Sender::default();
        p.packets(Duration::ZERO,&mut tx);
        p.packets(DEADLINE,&mut tx);
        let mut ack=Ack::default(); ack.io=0;
        p.acknowledge(&ack.packet(&mut Sender::default(),0));
        assert!(p.packets(Duration::from_secs(3),&mut tx).is_empty());
        assert!(p.packets(Duration::from_secs(10),&mut tx).is_empty());
        assert!(p.packets(Duration::from_secs(29),&mut tx).is_empty());
        let next=p.packets(Duration::from_secs(30),&mut tx);
        assert_eq!(Fragment::parse(&next[0]).unwrap().frame,1);
        assert_eq!(tx.io_frame,2);
    }
    #[test]
    fn response_during_backoff_does_not_publish_stale_measurement() {
        let mut p=Poller::default(); let mut tx=Sender::default();
        p.packets(Duration::ZERO,&mut tx);
        p.packets(DEADLINE,&mut tx);
        assert!(p.receive(USER,RESPONSE,&body(22,45),RESPONSE_DEADLINE).is_none());
        assert!(!p.packets(Duration::from_secs(12),&mut tx).is_empty());
        assert!(p.receive(USER,RESPONSE,&body(23,46),Duration::from_secs(12)).is_some());
    }
    #[test]
    fn only_valid_user_response_completes_pending_request() {
        let mut p=Poller::default(); let mut tx=Sender::default();
        p.packets(Duration::ZERO,&mut tx);
        assert!(p.receive(INNER,RESPONSE,&body(22,45),Duration::ZERO).is_none());
        assert!(p.receive(USER,RESPONSE,&[0;3],Duration::ZERO).is_none());
        assert!(p.receive(USER,RESPONSE,&body(22,45),Duration::ZERO).is_some());
        assert!(p.packets(Duration::from_secs(4),&mut tx).is_empty());
        assert!(!p.packets(INTERVAL,&mut tx).is_empty());
    }
    #[test]
    fn acknowledged_request_without_response_backs_off() {
        let mut p=Poller::default(); let mut tx=Sender::default();
        p.packets(Duration::ZERO,&mut tx);
        let mut ack=Ack::default(); ack.io=0;
        p.acknowledge(&ack.packet(&mut Sender::default(),0));
        assert!(p.packets(RESPONSE_DEADLINE,&mut tx).is_empty());
        assert!(p.packets(Duration::from_secs(19),&mut tx).is_empty());
        assert!(!p.packets(Duration::from_secs(20),&mut tx).is_empty());
    }

    #[test]
    fn delayed_reply_is_accepted_after_ack_deadline() {
        for acknowledged in [false,true] {
            let mut p=Poller::default(); let mut tx=Sender::default();
            p.packets(Duration::ZERO,&mut tx);
            if acknowledged {
                let mut ack=Ack::default(); ack.io=0;
                p.acknowledge(&ack.packet(&mut Sender::default(),0));
            }
            p.packets(DEADLINE,&mut tx);
            assert!(p.receive(USER,RESPONSE,&body(22,45),Duration::from_secs(3)).is_some());
            assert!(p.packets(Duration::from_secs(7),&mut tx).is_empty());
            assert!(!p.packets(Duration::from_secs(8),&mut tx).is_empty());
        }
    }

    #[test]
    fn ack_only_and_missing_initial_reply_do_not_keep_watchdog_alive() {
        let mut p=Poller::default(); let mut tx=Sender::default();
        let limit=Duration::from_secs(120);
        assert!(p.failure(limit,limit,0).is_none()); // not started
        p.packets(Duration::from_secs(5),&mut tx);
        let mut ack=Ack::default(); ack.io=0;
        p.acknowledge(&ack.packet(&mut Sender::default(),0));
        assert!(p.failure(Duration::from_secs(124),limit,0).is_none());
        assert!(p.failure(Duration::from_secs(125),limit,0).unwrap().starts_with("sensor response timeout:"));
        assert!(p.failure(Duration::from_secs(500),Duration::ZERO,0).is_none());
    }

    #[test]
    fn valid_unsupported_fields_refresh_transport_but_malformed_replies_do_not() {
        let mut p=Poller::default(); let mut tx=Sender::default();
        p.packets(Duration::ZERO,&mut tx);
        assert!(p.receive(USER,RESPONSE,&[0;3],Duration::from_secs(1)).is_none());
        assert!(p.receive(USER,RESPONSE,&body(255,255),Duration::from_secs(3)).is_some());
        let limit=Duration::from_secs(120);
        assert!(p.failure(Duration::from_secs(122),limit,0).is_none());
        assert!(p.failure(Duration::from_secs(123),limit,0).is_some());
    }

    #[test]
    fn lost_reply_frame_blocks_later_replies_until_session_is_reset() {
        use crate::av::ioctrl::Controls;
        let mut rx=Controls::default(); let mut camera=Sender::default();
        let mut p=Poller::default(); let mut tx=Sender::default();
        p.packets(Duration::ZERO,&mut tx);
        // Lose response frame 0. ACKs for outgoing requests cannot repair this
        // independent receive-side gap; even a fresh frame 1 must not skip it.
        camera.control(USER,RESPONSE,&body(22,45)).unwrap();
        let next=camera.control(USER,RESPONSE,&body(23,46)).unwrap();
        assert!(rx.accept(Fragment::parse(&next[0]).unwrap()).is_none());
        assert_eq!(rx.expected_frame(),0);
        assert!(p.failure(Duration::from_secs(120),Duration::from_secs(120),1).unwrap().contains("control_gaps=1"));
        let mut fresh_camera=Sender::default(); let mut fresh_rx=Controls::default();
        let reply=fresh_camera.control(USER,RESPONSE,&body(23,46)).unwrap();
        assert!(fresh_rx.accept(Fragment::parse(&reply[0]).unwrap()).is_some());
    }
}
