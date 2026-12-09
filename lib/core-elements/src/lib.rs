//! profluens-core-elements, the built-in pure-Rust elements.

pub mod flow;
pub mod io;
pub mod testing;

use profluens_core::element::Element;
use profluens_registry::Registry;

/// Register the built-in elements for name-based construction.
pub fn register(registry: &mut Registry) {
    registry.register(io::FileSrc::new("").desc());
    registry.register(io::FileSink::new("").desc());
    registry.register(io::GrowingFileSrc::new("").0.desc());
    registry.register(flow::Queue::new().desc());
    registry.register(&flow::PLAYBACK_BUFFER_DESC);
    registry.register(testing::TestSrc::new(0).desc());
    registry.register(testing::TestSink::new().0.desc());
}
