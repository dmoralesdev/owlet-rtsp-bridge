//! Opt-in room telemetry over the existing AV session. No media bytes or secrets.
use crate::av::{ioctrl::{Ack, USER}, packet::{Sender, take}};
use crate::put16;
use std::time::Duration;

pub const REQUEST: u32 = 0x3c0;
pub const RESPONSE: u32 = 0x3c1;
const INTERVAL: Duration = Duration::from_secs(5);
const DEADLINE: Duration = Duration::from_secs(2);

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
}
pub(crate) struct Poller {
    pending: Option<Pending>,
    due: Duration,
    backoff: Duration,
    disabled: bool,
}
impl Default for Poller {
    fn default() -> Self {
        Self { pending: None, due: Duration::ZERO, backoff: INTERVAL, disabled: false }
    }
}
impl Poller {
    pub fn packets(&mut self, now: Duration, tx: &mut Sender) -> Vec<Vec<u8>> {
        if self.disabled { return vec![]; }
        if let Some(p) = &mut self.pending {
            if now.saturating_sub(p.sent_at) >= DEADLINE {
                if !p.acked {
                    // Do not advance IO frame numbers past an unacknowledged gap.
                    // Disable telemetry for this session, leaving video intact.
                    self.disabled = true;
                }
                self.pending = None;
                self.backoff = (self.backoff * 2).min(Duration::from_secs(60));
                self.due = now + self.backoff;
                return vec![];
            }
            if !p.acked && now >= p.retry_at {
                p.retry_at = now + Duration::from_millis(500);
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
        self.pending = Some(Pending {
            packets: packets.clone(), last: tx.io_packet.wrapping_sub(1),
            sent_at: now, retry_at: now + Duration::from_millis(500), acked: false,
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
        if subtype != USER || kind != RESPONSE || now.saturating_sub(p.sent_at) >= DEADLINE {
            return None;
        }
        let reading = Reading::decode(body)?;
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
    fn bounded_retries_preserve_sequence_and_disable_without_ack() {
        let mut p = Poller::default(); let mut tx = Sender::default();
        let first = p.packets(Duration::ZERO, &mut tx);
        let retry = p.packets(Duration::from_millis(500), &mut tx);
        let a = Fragment::parse(&first[0]).unwrap(); let b = Fragment::parse(&retry[0]).unwrap();
        assert_eq!((a.frame,a.number,a.bytes),(b.frame,b.number,b.bytes));
        assert_ne!(&first[0][4..6], &retry[0][4..6]);
        assert!(p.packets(DEADLINE, &mut tx).is_empty());
        assert!(p.packets(Duration::from_secs(300), &mut tx).is_empty());
        assert_eq!(tx.io_frame,1);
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
        assert!(p.packets(DEADLINE,&mut tx).is_empty());
        assert!(p.packets(Duration::from_secs(11),&mut tx).is_empty());
        assert!(!p.packets(Duration::from_secs(12),&mut tx).is_empty());
    }
}
