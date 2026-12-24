// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if socklink_lib::bridge() {
        return;
    }
    socklink_lib::run()
}
