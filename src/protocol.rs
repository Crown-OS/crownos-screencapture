crownos_ipc::protocol! {
    pub mod protocol: "crownos-screenshot" {
        /// Finish the running recording and save it.
        notify stop();
        /// Save the running replay's buffer to `path`, returning the written path.
        fn save(path: String) -> String;
    }
}
