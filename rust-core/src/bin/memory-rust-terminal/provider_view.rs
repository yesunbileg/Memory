//! Bounded ordinary Mem provider-screen reducer; no paths, IDs or display text.

use serde::{Deserialize, Serialize};
use std::io::{self, Read};

const MAX_INPUT: u64 = 32 * 1024;
const MAX_ROWS: usize = 512;

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum ViewFilter {
    All,
    Wait,
    Done,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    // Exact IEEE timestamps as integer bits; no JSON float rounding may reorder ties.
    rows: Vec<(u64, bool)>,
    filter: ViewFilter,
    citation: Option<usize>,
    previous: Option<usize>,
}

#[derive(Debug, PartialEq, Serialize)]
struct Plan {
    version: u8,
    total: usize,
    waiting: usize,
    rows: Vec<usize>,
    selected: Option<usize>,
}

pub fn run() -> Result<Vec<u8>, &'static str> {
    let mut packet = Vec::new();
    io::stdin()
        .lock()
        .take(MAX_INPUT + 1)
        .read_to_end(&mut packet)
        .map_err(|_| "provider_view_unavailable")?;
    if packet.len() > MAX_INPUT as usize {
        return Err("invalid_provider_view");
    }
    let input = serde_json::from_slice(&packet).map_err(|_| "invalid_provider_view")?;
    let plan = plan(input)?;
    let mut bytes = serde_json::to_vec(&plan).map_err(|_| "provider_view_unavailable")?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn plan(input: Request) -> Result<Plan, &'static str> {
    let total = input.rows.len();
    if input.version != 1
        || total > MAX_ROWS
        || input
            .rows
            .iter()
            .any(|&(ts, _)| !f64::from_bits(ts).is_finite())
        || [input.citation, input.previous]
            .into_iter()
            .flatten()
            .any(|index| index >= total)
    {
        return Err("invalid_provider_view");
    }

    let waiting = input.rows.iter().filter(|&&(_, synced)| !synced).count();
    let mut rows: Vec<_> = input
        .rows
        .iter()
        .enumerate()
        .filter(|&(_, &(_, synced))| match input.filter {
            ViewFilter::All => true,
            ViewFilter::Wait => !synced,
            ViewFilter::Done => synced,
        })
        .map(|(i, _)| i)
        .collect();
    // Python used a stable descending sort. Contrary to total_cmp, equal
    // timestamps here include positive and negative zero.
    rows.sort_by(|&a, &b| {
        f64::from_bits(input.rows[b].0)
            .partial_cmp(&f64::from_bits(input.rows[a].0))
            .unwrap()
    });

    // A visible citation wins, then a visible previous selection, then first.
    let selected = [input.citation, input.previous]
        .into_iter()
        .flatten()
        .find(|index| rows.contains(index))
        .or_else(|| rows.first().copied());
    Ok(Plan {
        version: 1,
        total,
        waiting,
        rows,
        selected,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make(filter: ViewFilter) -> Request {
        Request {
            version: 1,
            rows: vec![
                (0.0_f64.to_bits(), true),
                ((-0.0_f64).to_bits(), false),
                (4.0_f64.to_bits(), true),
                (4.0_f64.to_bits(), false),
            ],
            filter,
            citation: Some(1),
            previous: Some(2),
        }
    }

    #[test]
    fn projection_and_priority_preserve_ties_and_filters() {
        let all = plan(make(ViewFilter::All)).unwrap();
        assert_eq!((all.total, all.waiting), (4, 2));
        assert_eq!(all.rows, [2, 3, 0, 1]);
        assert_eq!(all.selected, Some(1));
        let wait = plan(make(ViewFilter::Wait)).unwrap();
        assert_eq!(wait.rows, [3, 1]);
        assert_eq!(wait.selected, Some(1));
        let done = plan(make(ViewFilter::Done)).unwrap();
        assert_eq!(done.rows, [2, 0]);
        assert_eq!(done.selected, Some(2));
    }

    #[test]
    fn rejects_invalid_indices_and_handles_empty_selection() {
        let mut request = make(ViewFilter::All);
        request.previous = Some(4);
        assert_eq!(plan(request).unwrap_err(), "invalid_provider_view");
        let mut request = make(ViewFilter::All);
        request.rows.clear();
        request.previous = None;
        request.citation = None;
        assert_eq!(plan(request).unwrap().selected, None);
    }
}
