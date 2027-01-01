//! Compare experimental advice on the same scheduler, workloads and failures.
#![forbid(unsafe_code)]

mod actor;
mod advice;
mod calibration;
mod conformal;
mod control;
mod filter;
mod gp;
mod measure;
mod micro;
mod replay;
mod sensors;
mod tier;
mod workload;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    measure::run()
}
