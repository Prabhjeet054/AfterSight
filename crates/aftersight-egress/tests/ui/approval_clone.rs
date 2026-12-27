use aftersight_egress::ApprovalToken;

fn reuse(token: &ApprovalToken) -> ApprovalToken {
    token.clone()
}

fn main() {}
