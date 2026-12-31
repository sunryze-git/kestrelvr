//! The `io.github.sunryze_git.KestrelVR.Server1` interface (docs/server.md).

use std::collections::HashMap;
use std::sync::Arc;

use kestrel_dbus::{App, Device, Error, Headset, OpenXrRuntime, PairingRequest, SlimeVr};
use zbus::interface;
use zbus::message::Header;
use zbus::object_server::{ResponseDispatchNotifier, SignalEmitter};

use crate::daemon::Daemon;

#[derive(Debug)]
pub struct ServerInterface {
    daemon: Arc<Daemon>,
}

impl ServerInterface {
    pub fn new(daemon: Arc<Daemon>) -> Self {
        Self { daemon }
    }
}

#[interface(name = "io.github.sunryze_git.KestrelVR.Server1")]
impl ServerInterface {
    async fn start_pairing(
        &self,
        seconds: u32,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<(), Error> {
        let owner = header.sender().map(ToString::to_string);
        self.daemon.start_pairing(seconds, owner).await
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "zbus passes the header by value"
    )]
    fn accept_pairing_requests(&self, #[zbus(header)] header: Header<'_>) {
        if let Some(client) = header.sender() {
            self.daemon.accept_pairing_requests(client.to_string());
        }
    }

    async fn stop_pairing(&self) {
        self.daemon.stop_pairing().await;
    }

    async fn enter_pairing_code(&self, id: u64, code: &str) -> Result<(), Error> {
        self.daemon.enter_pairing_code(id, code).await
    }

    async fn reject_pairing_request(&self, id: u64) -> Result<(), Error> {
        self.daemon.reject_pairing_request(id).await
    }

    async fn revoke_device(&self, public_key: &str) -> Result<(), Error> {
        self.daemon.revoke_device(public_key).await
    }

    async fn set_setting(&self, key: &str, value: &str) -> Result<(), Error> {
        self.daemon.set_setting(key, value).await
    }

    async fn reset_setting(&self, key: &str) -> Result<(), Error> {
        self.daemon.reset_setting(key).await
    }

    fn stop_session(&self) {
        self.daemon.stop_session();
    }

    /// Stops after the reply is sent, since the daemon may exit at once.
    fn stop_server(&self) -> ResponseDispatchNotifier<()> {
        let (reply, sent) = ResponseDispatchNotifier::new(());
        let daemon = Arc::clone(&self.daemon);
        tokio::spawn(async move {
            sent.await;
            daemon.stop_server();
        });
        reply
    }

    async fn start_app(&self, id: &str) -> Result<(), Error> {
        self.daemon.start_app(id).await
    }

    async fn add_app(&self, name: &str, command: &str) -> Result<String, Error> {
        self.daemon.add_app(name, command).await
    }

    async fn remove_app(&self, id: &str) -> Result<(), Error> {
        self.daemon.remove_app(id).await
    }

    async fn set_autostart(&self, id: &str, on: bool) -> Result<(), Error> {
        self.daemon.set_autostart(id, on).await
    }

    async fn make_default_runtime(&self) -> Result<(), Error> {
        self.daemon.make_default_runtime().await
    }

    async fn restore_previous_runtime(&self) -> Result<(), Error> {
        self.daemon.restore_previous_runtime().await
    }

    #[zbus(property(emits_changed_signal = "const"))]
    #[allow(clippy::unused_self, reason = "zbus properties take self")]
    fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").into()
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn fingerprint(&self) -> String {
        self.daemon.fingerprint().to_string()
    }

    #[zbus(property)]
    fn address(&self) -> String {
        self.daemon
            .address()
            .map_or_default(|address| address.to_string())
    }

    #[zbus(property)]
    fn state(&self) -> String {
        self.daemon.session_state().as_str().into()
    }

    #[zbus(property)]
    fn headset(&self) -> Headset {
        self.daemon.headset()
    }

    #[zbus(property)]
    fn apps(&self) -> u32 {
        self.daemon.apps()
    }

    #[zbus(property)]
    fn app_list(&self) -> Vec<App> {
        self.daemon.app_list()
    }

    #[zbus(property)]
    fn last_error(&self) -> String {
        self.daemon.last_error()
    }

    #[zbus(property)]
    fn pairing(&self) -> bool {
        self.daemon.is_pairing()
    }

    #[zbus(property)]
    fn pairing_requests(&self) -> Vec<PairingRequest> {
        self.daemon.pairing_requests()
    }

    #[zbus(property)]
    fn devices(&self) -> zbus::fdo::Result<Vec<Device>> {
        self.daemon.devices().map_err(zbus::fdo::Error::Failed)
    }

    #[zbus(property)]
    fn settings(&self) -> HashMap<String, String> {
        self.daemon.setting_values()
    }

    #[zbus(property)]
    fn telemetry(&self) -> HashMap<String, f64> {
        self.daemon.telemetry()
    }

    #[zbus(property)]
    fn stream_settings(&self) -> HashMap<String, String> {
        self.daemon.stream_settings()
    }

    #[zbus(property, name = "OpenXRRuntime")]
    fn openxr_runtime(&self) -> OpenXrRuntime {
        self.daemon.openxr_runtime()
    }

    #[zbus(property, name = "SlimeVR")]
    fn slimevr(&self) -> SlimeVr {
        self.daemon.slimevr()
    }

    #[zbus(signal)]
    pub async fn pairing_requested(
        emitter: &SignalEmitter<'_>,
        id: u64,
        name: &str,
        address: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub async fn pairing_finished(
        emitter: &SignalEmitter<'_>,
        id: u64,
        result: &str,
        message: &str,
    ) -> zbus::Result<()>;
}
