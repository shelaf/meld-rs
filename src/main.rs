// SPDX-License-Identifier: GPL-2.0-or-later
use gtk::glib;

fn main() -> glib::ExitCode {
    if let Err(e) = meld::config::init() {
        eprintln!("meld: {e}");
        return glib::ExitCode::FAILURE;
    }
    meld::app::run()
}
