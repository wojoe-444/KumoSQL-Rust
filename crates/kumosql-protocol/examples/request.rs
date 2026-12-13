use kumosql_protocol::{dispatch, MAX_REQUEST_BYTES};
use std::io::{self, Read};
fn main() -> io::Result<()> {
    let mut bytes = vec![];
    io::stdin()
        .lock()
        .take((MAX_REQUEST_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    println!("{}", dispatch(&bytes));
    Ok(())
}
