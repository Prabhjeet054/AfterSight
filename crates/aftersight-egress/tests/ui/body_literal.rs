use aftersight_egress::OutboundBody;

fn main() {
    // Even with a valid value for every field, the field is private.
    let _body = OutboundBody { ..OutboundBody::empty() };
}
