use anyhow::Context;
use anyhow::Result;
use nvim_rs::Neovim;
use nvim_rs::call_args;
use nvim_rs::rpc::IntoVal;
use rmpv::Value;

use super::api_info::ApiInformation;
use super::api_info::parse_api_info;
use super::nvim_dict;
use super::nvim_exec_output;
use crate::bridge::NeovimWriter;
use crate::cmd_line::CmdLineSettings;
use crate::settings::SettingLocation;
use crate::settings::Settings;
use crate::settings::config::config_path;
use crate::version::BUILD_VERSION;

const INIT_LUA: &str = include_str!("../../lua/init.lua");
/// Attach mode's first request: records what this session is about to change in an nvim it did not
/// start and defines `_G.__neovide_attach.cleanup(chan)`, which puts it back.
const ATTACH_RECORD_LUA: &str = include_str!("../../lua/attach_record.lua");

pub async fn get_api_information(nvim: &Neovim<NeovimWriter>) -> Result<ApiInformation> {
    // Retrieve the channel number for communicating with neovide.
    let api_info = nvim.get_api_info().await.context("Error getting API info")?;

    let version = nvim_exec_output(nvim, "version").await?;
    log::info!("Neovim version: {version:#?}");
    let version_str = version.lines().next().unwrap_or_default();
    parse_api_info(&api_info, version_str).context("Failed to parse Neovim api information")
}

/// Neovide's own clipboard provider goes into nvim for a session on a server (where nvim's own
/// may not reach this machine's clipboard), unless the settings keep nvim's own
/// (`CmdLineSettings::remote_clipboard`).
fn registers_clipboard(remote: bool, remote_clipboard: bool) -> bool { remote && remote_clipboard }

pub async fn setup_neovide_specific_state(
    nvim: &Neovim<NeovimWriter>,
    remote: bool,
    api_information: &ApiInformation,
    settings: &Settings,
) -> Result<()> {
    let attached = remote && settings.get::<CmdLineSettings>().attach_mode;

    // Before anything else changes the nvim, so that whatever this session puts in from here on
    // has a record to be undone by, even if the session fails half way.
    if attached {
        nvim.exec_lua(
            ATTACH_RECORD_LUA,
            call_args![nvim_dict! { "chan" => api_information.channel }],
        )
        .await
        .context("Could not record the nvim before attaching to it")?;
    }

    // Set variable indicating to user config that neovide is being used.
    nvim.set_var("neovide", Value::from(true))
        .await
        .context("Could not communicate with neovim process")?;

    // What a `ginit.vim` does cannot be told from the person's own settings, so nothing could undo
    // it in an nvim this UI attached to: it is run only for a session of Neovide's own.
    if !attached {
        nvim.exec2("runtime! ginit.vim", nvim_dict!())
            .await
            .context("Error encountered in ginit.vim ")?;
    }

    // Set details about the neovide version.
    nvim.set_client_info(
        "neovide",
        nvim_dict! {
            "major" =>env!("CARGO_PKG_VERSION_MAJOR"),
            "minor" =>env!("CARGO_PKG_VERSION_MINOR"),
            "patch" =>env!("CARGO_PKG_VERSION_PATCH")
        },
        "ui",
        nvim_dict! {},
        nvim_dict! {},
    )
    .await
    .context("Error setting client info")?;

    let register_clipboard =
        registers_clipboard(remote, settings.get::<CmdLineSettings>().remote_clipboard);
    let register_right_click = cfg!(target_os = "windows");

    let setting_locations = settings.setting_locations();
    let global_variable_settings = setting_locations
        .iter()
        .filter_map(|s| match s {
            SettingLocation::NeovideGlobal(setting) => Some(Value::from(setting.to_owned())),
            _ => None,
        })
        .collect::<Vec<_>>();
    let option_settings = setting_locations
        .iter()
        .filter_map(|s| match s {
            SettingLocation::NeovimOption(setting) => Some(Value::from(setting.to_owned())),
            _ => None,
        })
        .collect::<Vec<_>>();

    nvim.exec_lua(
        INIT_LUA,
        call_args![nvim_dict! {
            "neovide_channel_id" => api_information.channel,
            "neovide_version" => BUILD_VERSION,
            "config_path" => config_path().to_string_lossy().into_owned(),
            "register_clipboard" => register_clipboard,
            "register_right_click" => register_right_click,
            "remote" => remote,
            "attached" => attached,
            "global_variable_settings" => global_variable_settings,
            "option_settings" => option_settings,
        }],
    )
    .await
    .context("Error when running Neovide init.lua")?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use nvim_rs::Neovim;
    use nvim_rs::call_args;
    use rmpv::Value;

    use super::get_api_information;
    use super::registers_clipboard;
    use super::setup_neovide_specific_state;
    use crate::bridge::NeovimWriter;
    use crate::bridge::session::NeovimInstance;
    use crate::bridge::session::NeovimSession;
    use crate::cmd_line::CmdLineSettings;
    use crate::settings::Settings;

    fn nvim_bin() -> String { std::env::var("NEOVIM_BIN").unwrap_or_else(|_| "nvim".to_owned()) }

    /// Runs one case of `setup_tests.lua` (Neovide's Lua in a headless nvim, the bridge's setup
    /// steps reproduced there) and fails with what the case said.
    fn lua_case(case: &str, macunix: bool) {
        let root = env!("CARGO_MANIFEST_DIR");
        let output = Command::new(nvim_bin())
            .args(["--clean", "--headless", "-n", "-i", "NONE", "-l"])
            .arg(format!("{root}/src/bridge/setup_tests.lua"))
            .arg(case)
            .arg(format!("{root}/lua"))
            .arg(if macunix { "1" } else { "0" })
            .env("NVIM_LOG_FILE", "/dev/null")
            .output()
            .expect("nvim must be on PATH (or NEOVIM_BIN) for this test");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.lines().any(|line| line == "ok"),
            "{case} ({}): {stdout}{stderr}",
            output.status
        );
    }

    /// What an attach changes in a person's nvim (variables, options, commands, autocommands,
    /// watchers, `_G`) is gone again after the cleanup for its channel, and a cleanup for any
    /// other channel changes nothing. Also with macOS's extra autocommands and watcher.
    #[test]
    fn attach_then_cleanup_leaves_the_snapshot_equal() {
        lua_case("attach_then_cleanup_leaves_the_snapshot_equal", false);
        lua_case("attach_then_cleanup_leaves_the_snapshot_equal", true);
    }

    /// A second attach before a cleanup replaces the first one's autocommands and watchers
    /// instead of adding to them, and its cleanup still restores the nvim as it was before both.
    #[test]
    fn a_second_attach_replaces_the_forks_autocommands() {
        lua_case("a_second_attach_replaces_the_forks_autocommands", false);
        lua_case("a_second_attach_replaces_the_forks_autocommands", true);
    }

    /// The record goes with its UI's channel whoever ends it (a hang-up, a `:connect` typed in
    /// the UI, a lost connection), and another UI leaving changes nothing.
    #[test]
    fn the_record_goes_when_its_ui_leaves() {
        lua_case("the_record_goes_when_its_ui_leaves", false);
    }

    /// A launch that ends after the record and before its UI attaches leaves nothing: the record looks at its
    /// channel until a UI of it is up, and runs the cleanup once the channel is gone.
    #[test]
    fn the_record_goes_when_its_channel_ends_before_a_ui() {
        lua_case("the_record_goes_when_its_channel_ends_before_a_ui", false);
    }

    /// A person whose config defines `WatchGlobal` (or a `:NeovideFocus`) gets theirs back.
    #[test]
    fn a_persons_own_watchglobal_is_put_back() {
        lua_case("a_persons_own_watchglobal_is_put_back", false);
    }

    /// The `<D-q>` quit map is never made in attach mode, even where `has('macunix')` is 1.
    #[test]
    fn no_d_q_map_in_attach_mode_even_on_macunix() {
        lua_case("no_d_q_map_in_attach_mode_even_on_macunix", true);
    }

    /// A quit in attach mode closes the UI's channel and asks or runs nothing in nvim.
    #[test]
    fn quit_in_attach_mode_closes_the_channel_and_nvim_lives() {
        lua_case("quit_in_attach_mode_closes_the_channel_and_nvim_lives", false);
    }

    /// The attached quit closes the channel it came on, not `g:neovide_channel_id` (the last UI to attach).
    #[test]
    fn attached_quit_closes_its_own_channel_not_the_last_attachers() {
        lua_case("attached_quit_closes_its_own_channel_not_the_last_attachers", false);
    }

    #[derive(Clone)]
    struct Quiet;

    impl nvim_rs::Handler for Quiet {
        type Writer = NeovimWriter;
    }

    /// `ginit.vim` runs for a session of Neovide's own and never in attach mode, where the record
    /// is in place before anything else.
    #[tokio::test]
    async fn no_ginit_in_attach_mode() {
        let runtime = concat!(env!("CARGO_MANIFEST_DIR"), "/src/bridge/test_runtime");
        for attach_mode in [false, true] {
            let settings = Settings::new();
            let mut cmdline = CmdLineSettings::default();
            cmdline.attach_mode = attach_mode;
            cmdline.remote_clipboard = false;
            settings.set(&cmdline);
            let mut command = tokio::process::Command::new(nvim_bin());
            command.args(["--clean", "--embed", "-n", "-i", "NONE"]);
            command.env("NVIM_LOG_FILE", "/dev/null");
            let session = NeovimSession::new(NeovimInstance::Embedded(command), Quiet, None)
                .await
                .expect("nvim must be on PATH (or NEOVIM_BIN) for this test");
            let nvim: &Neovim<NeovimWriter> = &session.neovim;
            // An embedded nvim runs `--cmd` only once a UI attached, so the path is set here.
            nvim.command(&format!("set runtimepath^={runtime}")).await.unwrap();
            let api = get_api_information(nvim).await.unwrap();
            setup_neovide_specific_state(nvim, true, &api, &settings).await.unwrap();

            let ran = nvim.get_var("ginit_ran").await.is_ok();
            let record = nvim
                .exec_lua(
                    "local r = rawget(_G, '__neovide_attach') return type(r) == 'table' and r.chan or false",
                    call_args![],
                )
                .await
                .unwrap();
            session.hang_up.hang_up();

            if attach_mode {
                assert!(!ran, "ginit.vim ran in attach mode");
                assert_eq!(
                    record,
                    Value::from(api.channel),
                    "attach mode keeps no record of its channel"
                );
            } else {
                assert!(
                    ran,
                    "ginit.vim did not run for a session of Neovide's own, so the case proves nothing"
                );
                assert_eq!(
                    record,
                    Value::from(false),
                    "a session of Neovide's own keeps an attach record"
                );
            }
        }
    }

    /// Neovide's own clipboard goes into nvim only for a session on a server, and only while the
    /// settings ask for it: a host whose attached nvim keeps its own provider turns it off.
    #[test]
    fn the_clipboard_is_registered_only_for_a_server_session_that_wants_it() {
        assert!(registers_clipboard(true, true));
        assert!(!registers_clipboard(true, false));
        assert!(!registers_clipboard(false, true));
        assert!(!registers_clipboard(false, false));
    }
}
