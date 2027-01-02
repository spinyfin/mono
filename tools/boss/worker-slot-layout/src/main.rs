//! Prints the app's generated `WorkerSlotLayout.swift`.

fn main() {
    print!("{}", boss_worker_slot_layout::swift::declarations());
}
