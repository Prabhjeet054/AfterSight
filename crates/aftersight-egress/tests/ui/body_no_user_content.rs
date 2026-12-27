use aftersight_egress::OutboundBody;

fn main() {
    let _body = OutboundBody::no_user_content(b"frame text".to_vec());
}
