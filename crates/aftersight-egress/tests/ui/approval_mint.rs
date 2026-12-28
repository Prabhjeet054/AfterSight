use aftersight_egress::{ApprovalToken, OutboundBody};

fn main() {
    let body = OutboundBody::empty();
    let _preview = ApprovalToken::preview(&body, 0);
    let _system = ApprovalToken::system(aftersight_egress::Initiator::User, &body);
}
