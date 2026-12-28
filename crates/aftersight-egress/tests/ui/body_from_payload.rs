// A payload becomes a body only inside the broker, after approval.
use std::sync::Arc;

use aftersight_egress::OutboundBody;
use aftersight_scrub::outbound::{
    ContextSource, JsonFormat, OutboundPayloadBuilder, OutboundPolicy, PseudonymKey,
};

fn main() {
    let mut builder =
        OutboundPayloadBuilder::new(OutboundPolicy::default(), &PseudonymKey::new([0; 32]), [0; 16]);
    builder
        .add(ContextSource::Frame { frame_id: 1, bundle_id: None, url: None, text: "x".into() })
        .unwrap();
    let (payload, _) = builder.build(Arc::new(JsonFormat)).unwrap();
    let _body = OutboundBody::from_payload(&payload);
}
