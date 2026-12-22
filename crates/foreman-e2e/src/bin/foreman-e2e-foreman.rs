use foreman_cli::{DoctorHostPaths, run_with_doctor_host_paths};

fn main() {
    std::process::exit(run_with_doctor_host_paths(DoctorHostPaths::from_e2e_env()));
}
