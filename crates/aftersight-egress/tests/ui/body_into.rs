use aftersight_egress::OutboundBody;

fn main() {
    let frame_text: &str = "frame text";
    let _body: OutboundBody = frame_text.into();
}
