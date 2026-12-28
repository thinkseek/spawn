#[test]
fn persisted_bundle_cross_bind_rejects_producer_model_mismatch_and_thin_omission() {
    let (gk, _, vd, trust) = standard_trust(17, "gate-runner-pm", b"gate-bin-pm", None);
    let (m, s) = added(b"pub fn ok() {}\n");
    let base = "1".repeat(40);
    let result = "2".repeat(40);
    let (s0, s1) = (Sha256::of(b"s0"), Sha256::of(b"s1"));
    let mut ev = evidence(
        43,
        &base,
        &result,
        s0,
        s1,
        "agent_worker_objective_7",
        gate_acc(),
    );
    ev.producer_model = Some("claude-sonnet-4-5".into());
    attach_gate(&mut ev, &gk, "gate-runner-pm", vd, b"pm-bundle", &m);
    let bundle = plain_bundle(
        std::slice::from_ref(&ev),
        std::slice::from_ref(&m),
        std::slice::from_ref(&s),
    );
    let link = &bundle.links.as_slice()[0];
    cross_bind_link(43, &ev, link).expect("matching producer model cross-binds");

    let mut no_model = ev.clone();
    no_model.producer_model = None;
    let mut wrong_model = ev.clone();
    wrong_model.producer_model = Some("claude-opus-4-5".into());
    let thin_link = ChainLink {
        producer_model: None,
        ..link.clone()
    };
    let wrong_link = ChainLink {
        producer_model: Some(Text::new("gpt-5").expect("model")),
        ..link.clone()
    };
    cross_bind_link(43, &no_model, &thin_link).expect("matching absent models cross-bind");
    for (label, evidence, candidate) in [
        ("bundle thin link omits PG model", &ev, &thin_link),
        ("PG absent bundle claims model", &no_model, link),
        ("different model", &ev, &wrong_link),
    ] {
        let err = cross_bind_link(43, evidence, candidate)
            .expect_err(&format!("{label} must fail closed"));
        assert!(
            matches!(err, TaskChainVerifyError::Cryptographic(ref msg) if msg.contains("producer_model")),
            "{label}: got {err:?}"
        );
    }

    let receipt = verify_chain(&bundle, &trust, verify_ed25519_raw).expect("verifies");
    let dig = receipt.chain_digest.to_string();
    let raw = serde_json::to_value(&bundle).expect("json");
    verify_persisted_bundle_against_evidence(43, &ev, &dig, &raw, &trust)
        .expect("matching persisted bundle verifies");

    // Attacker strips producer_model from the persisted bundle (thin-chain bypass attempt).
    let mut stripped = raw.clone();
    stripped["links"][0]
        .as_object_mut()
        .expect("link object")
        .remove("producer_model");
    assert!(matches!(
        verify_persisted_bundle_against_evidence(43, &ev, &dig, &stripped, &trust),
        Err(TaskChainVerifyError::Cryptographic(ref msg)) if msg.contains("producer_model")
    ));
    assert!(matches!(
        verify_persisted_bundle_against_evidence(43, &wrong_model, &dig, &raw, &trust),
        Err(TaskChainVerifyError::Cryptographic(ref msg)) if msg.contains("producer_model")
    ));
    assert!(matches!(
        verify_persisted_bundle_against_evidence(43, &no_model, &dig, &raw, &trust),
        Err(TaskChainVerifyError::Cryptographic(ref msg)) if msg.contains("producer_model")
    ));
}
