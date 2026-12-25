#![allow(clippy::unwrap_used)]

// [修改内容→影响范围→验证方式]
// 验证 msp::handle_with_embedder 将向量 Embedder 传入 context.request，且旧 handle 入口兼容；
// 仅影响 MSP 引擎入口集成测试，通过 cargo test -p gswiki-engine --test msp_embedder_entry 验证。

use std::sync::atomic::{AtomicUsize, Ordering};

use gswiki_domain::{CanonicalPayload, KnowledgeId};
use gswiki_engine::{
    model::Embedder,
    msp::{self, Envelope, EventKind},
    vector::VectorIndex,
    CanonicalEngine, CommandControl, Store,
};

struct CountingEmbedder {
    calls: AtomicUsize,
}

impl Embedder for CountingEmbedder {
    fn embed(&self, texts: &[String]) -> gswiki_engine::Result<Vec<Vec<f32>>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(texts.iter().map(|_| vec![1.0; self.dim()]).collect())
    }

    fn model(&self) -> &str {
        "msp-counting-test"
    }

    fn dim(&self) -> usize {
        4
    }
}

#[test]
fn handle_with_embedder_uses_embedder_for_context_and_legacy_handle_still_works() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let id = KnowledgeId::new();
    CanonicalEngine::new(&mut store)
        .publish(
            id.clone(),
            CanonicalPayload::Concept {
                name: "订单异常处理".into(),
                aliases: vec![],
                summary: "先核对订单状态与支付流水，再决定退款或重试。".into(),
            },
            None,
            CommandControl::new("msp-embedder-test", "publish concept", id.as_str()),
        )
        .unwrap();

    let embedder = CountingEmbedder {
        calls: AtomicUsize::new(0),
    };
    VectorIndex::new(&store).refresh_with(&embedder).unwrap();
    embedder.calls.store(0, Ordering::SeqCst);

    let envelope = Envelope::new("dsh", EventKind::ContextRequest)
        .with_payload(serde_json::json!({ "prompt": "订单异常处理" }));
    let result = msp::handle_with_embedder(&mut store, &envelope, Some(&embedder)).unwrap();
    assert_eq!(result.event, "context.request");
    assert!(
        embedder.calls.load(Ordering::SeqCst) > 0,
        "handle_with_embedder 应在向量检索中调用传入的 Embedder"
    );

    let legacy_context = msp::handle(&mut store, &envelope).unwrap();
    assert_eq!(legacy_context.event, "context.request");

    let feedback = Envelope::new("dsh", EventKind::SignalFeedback)
        .with_payload(serde_json::json!({ "content": "旧入口事件分发仍正常", "rating": 1 }));
    assert!(msp::handle(&mut store, &feedback)
        .unwrap()
        .feedback_id
        .is_some());
}
