// Only the outbound pipeline builds an `OutboundPayload`: no literal, no
// constructor from bytes or text.
use aftersight_scrub::outbound::OutboundPayload;

fn main() {
    let _payload = OutboundPayload { bytes: Vec::new() };
}
