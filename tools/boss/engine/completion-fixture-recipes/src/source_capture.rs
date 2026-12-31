//! Shared source collector instrumentation for completion fixtures.

/// Instantiate against the caller's completion identity and fixture constructor.
#[macro_export]
macro_rules! counting_source_collector {
    () => {
        /// Collector that returns `packet` and counts how many times it was invoked.
        pub fn counting_source_collector(calls: Arc<AtomicUsize>, packet: SourcePacket) -> SourcePacketCollector {
            let fixture_packet = packet.clone();
            let collect: PacketCollectFn = Arc::new(move |url, _observed, _branch, _metadata| {
                let packet = packet.clone();
                let calls = calls.clone();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(url, packet.canonical_pr_url);
                    Ok(packet)
                })
            });
            SourcePacketCollector::fixture(collect, fixture_packet)
        }
    };
}
