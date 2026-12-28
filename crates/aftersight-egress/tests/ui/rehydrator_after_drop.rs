// The reverse map is unreachable once the request has dropped it.
use std::sync::Arc;

use aftersight_scrub::outbound::{
    ContextSource, JsonFormat, OutboundPayloadBuilder, OutboundPolicy, PseudonymKey,
};

fn main() {
    let mut builder =
        OutboundPayloadBuilder::new(OutboundPolicy::default(), &PseudonymKey::new([0; 32]), [0; 16]);
    builder
        .add(ContextSource::Frame { frame_id: 1, bundle_id: None, url: None, text: "x".into() })
        .unwrap();
    let (_payload, back) = builder.build(Arc::new(JsonFormat)).unwrap();
    drop(back);
    // The reverse map is gone with its owner (and wiped by its Drop).
    let _ = back.rehydrate("[PERSON_1]");
}
