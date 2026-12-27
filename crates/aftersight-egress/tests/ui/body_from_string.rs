use aftersight_egress::OutboundBody;

fn main() {
    let text = String::from("frame text the user saw");
    let _body: OutboundBody = OutboundBody::from(text);
}
