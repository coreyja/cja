use tracing_subscriber::{
    Layer, Registry,
    filter::{LevelFilter, Targets},
};
use tracing_tree::HierarchicalLayer;

fn output(json: bool) -> Box<dyn Layer<Registry> + Send + Sync> {
    if json {
        tracing_subscriber::fmt::layer()
            .json()
            .with_current_span(true)
            .boxed()
    } else {
        let hierarchical = HierarchicalLayer::default()
            .with_writer(std::io::stdout)
            .with_indent_lines(true)
            .with_indent_amount(2)
            .with_thread_names(true)
            .with_thread_ids(true)
            .with_verbose_exit(true)
            .with_verbose_entry(true)
            .with_targets(true);

        hierarchical.boxed()
    }
}

pub(crate) fn layer() -> impl Layer<Registry> + Send + Sync {
    filtered(std::env::var("JSON_LOGS").is_ok())
}

fn filtered(json: bool) -> impl Layer<Registry> + Send + Sync {
    // A global veto also protects exporters installed after stdout.
    output(json).and_then(
        Targets::new()
            .with_default(LevelFilter::TRACE)
            .with_target("webauthn_rs", LevelFilter::INFO)
            .with_target("webauthn_rs_core", LevelFilter::INFO),
    )
}

#[test]
fn cap_applies_across_layers() {
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::{EnvFilter, prelude::*};
    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<tracing::Level>>>);
    impl<S: tracing::Subscriber> Layer<S> for Sink {
        fn on_event(&self, e: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
            self.0.lock().unwrap().push(*e.metadata().level());
        }
        fn on_new_span(
            &self,
            a: &tracing::span::Attributes<'_>,
            _: &tracing::Id,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            self.0.lock().unwrap().push(*a.metadata().level());
        }
    }
    for json in [false, true] {
        let sink = Sink::default();
        let sub = Registry::default()
            .with(filtered(json))
            .with(sink.clone().with_filter(LevelFilter::TRACE))
            .with(EnvFilter::new("trace,[request]=trace"));
        tracing::subscriber::with_default(sub, || {
            let _span = tracing::info_span!("request").entered();
            macro_rules! probe {($t:literal)=>{{
tracing::debug!(target:$t,"private");
tracing::trace!(target:$t,"private");
let _a=tracing::debug_span!(target:$t,"private");
let _b=tracing::trace_span!(target:$t,"private");
tracing::info!(target:$t,"safe");
}}}
            probe!("webauthn_rs");
            probe!("webauthn_rs_core");
            probe!("webauthn_rs::x");
            probe!("webauthn_rs_core::x");
            tracing::debug!("other");
        });
        use tracing::Level;
        assert_eq!(
            *sink.0.lock().unwrap(),
            [
                Level::INFO,
                Level::INFO,
                Level::INFO,
                Level::INFO,
                Level::INFO,
                Level::DEBUG
            ]
        );
    }
}
