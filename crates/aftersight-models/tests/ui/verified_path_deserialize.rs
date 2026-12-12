use aftersight_models::VerifiedModelPath;

fn main() {
    let _forged: VerifiedModelPath = serde_json::from_str("{\"dir\": \"/tmp/evil\"}").unwrap();
}
