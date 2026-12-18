//! A boxed `tonic::Status`, cheap to return by value. `?` converts in both
//! directions.
use std::ops::Deref;

use tonic::Status;

#[derive(Debug)]
pub struct Refusal(Box<Status>);

impl Deref for Refusal {
    type Target = Status;

    fn deref(&self) -> &Status {
        &self.0
    }
}

impl From<Status> for Refusal {
    fn from(status: Status) -> Self {
        Self(Box::new(status))
    }
}

impl From<Refusal> for Status {
    fn from(refusal: Refusal) -> Self {
        *refusal.0
    }
}
