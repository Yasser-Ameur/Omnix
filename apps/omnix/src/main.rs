//! The `omnix` binary: the library's `run_with_plugins` with the plugins of
//! this package's own features, `hello` when it is on and none otherwise.
//! A plugin's own repository builds its `omnix` the same way, with its
//! plugin in the list.

// One `push` per plugin under its own feature, so none is compiled in
// unless enabled.
#[allow(clippy::vec_init_then_push)]
fn main() {
    #[allow(unused_mut)]
    let mut plugins: Vec<std::sync::Arc<dyn omnix::plugin::Plugin>> = Vec::new();
    #[cfg(feature = "hello")]
    plugins.push(std::sync::Arc::new(omnix_plugin_hello::Hello));
    omnix_app::run_with_plugins(plugins);
}
