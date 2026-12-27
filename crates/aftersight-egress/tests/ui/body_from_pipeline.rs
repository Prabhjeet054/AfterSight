use aftersight_egress::OutboundBody;

fn main() {
    let _body = OutboundBody::from_pipeline(b"frame text".to_vec());
}
