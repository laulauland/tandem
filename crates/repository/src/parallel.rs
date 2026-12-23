//! Several bucket reads at the same time.

use anyhow::{anyhow, Result};

/// The result of `read` for each item, in the order of `items`. The first error
/// ends its reader, and the others finish their share.
pub(super) fn read_all<T: Sync, R: Send>(
    items: &[T],
    readers: usize,
    read: impl Fn(&T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    let share = items.len().div_ceil(readers).max(1);
    let read = &read;
    let shares: Vec<Vec<R>> = std::thread::scope(|scope| {
        let threads: Vec<_> = items
            .chunks(share)
            .map(|items| scope.spawn(move || items.iter().map(read).collect::<Result<Vec<R>>>()))
            .collect();
        threads
            .into_iter()
            .map(|thread| {
                thread
                    .join()
                    .map_err(|_| anyhow!("a bucket reader panicked"))?
            })
            .collect::<Result<_>>()
    })?;
    Ok(shares.into_iter().flatten().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_keep_the_order_and_an_error_is_returned() {
        for count in 0..20u32 {
            let items: Vec<u32> = (0..count).collect();
            assert_eq!(read_all(&items, 4, |&item| Ok(item)).unwrap(), items);
        }
        let error = read_all(&[1, 2, 3], 2, |&item| {
            anyhow::ensure!(item != 3, "three");
            Ok(())
        });
        assert_eq!(error.unwrap_err().to_string(), "three");
    }
}
