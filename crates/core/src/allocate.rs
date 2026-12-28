//! Shares a viewer's bandwidth between the videos they are watching.

use meetkit_protocol::Layer;

/// One video a viewer wants.
#[derive(Debug, Clone)]
pub struct Request {
    /// Higher goes first.
    pub priority: u8,
    /// Expected bits per second of each layer, smallest first.
    pub rates: Vec<u64>,
    /// Best layer worth sending for the size on screen.
    pub max_layer: usize,
    /// Layer being sent now, used to avoid flapping.
    pub current: Option<usize>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Allocation {
    /// Layer per request, in order. `None` means paused.
    pub layers: Vec<Option<usize>>,
    /// Rate needed for everyone's best layer.
    pub ideal: u64,
    /// Rate needed for the next upgrade, or `ideal` when nothing is missing.
    pub next_step: u64,
}

/// Extra room required before moving up, so an estimate hovering at the edge doesn't flap.
const UPGRADE_MARGIN: f64 = 1.10;

/// Everyone gets their smallest layer first, in priority order. What is left buys upgrades, one
/// step at a time, again in priority order.
pub fn allocate(budget: u64, requests: &[Request]) -> Allocation {
    let mut order: Vec<usize> = (0..requests.len()).filter(|&i| !requests[i].rates.is_empty()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(requests[i].priority));

    let top = |r: &Request| r.max_layer.min(r.rates.len() - 1);
    let ideal: u64 = order.iter().map(|&i| requests[i].rates[top(&requests[i])]).sum();
    let mut layers = vec![None; requests.len()];
    let mut used = 0u64;
    let mut next_step = None;

    let fits = |used: u64, extra: u64, holding: bool| {
        let need = (used + extra) as f64;
        need * if holding { 1.0 } else { UPGRADE_MARGIN } <= budget as f64
    };

    for &i in &order {
        let r = &requests[i];
        if fits(used, r.rates[0], r.current.is_some()) {
            layers[i] = Some(0);
            used += r.rates[0];
        } else {
            next_step.get_or_insert(used + r.rates[0]);
        }
    }
    loop {
        let mut upgraded = false;
        for &i in &order {
            let r = &requests[i];
            let Some(at) = layers[i] else { continue };
            if at >= top(r) {
                continue;
            }
            let extra = r.rates[at + 1].saturating_sub(r.rates[at]);
            if fits(used, extra, r.current.is_some_and(|c| c > at)) {
                layers[i] = Some(at + 1);
                used += extra;
                upgraded = true;
            } else {
                next_step.get_or_insert(used + extra);
            }
        }
        if !upgraded {
            break;
        }
    }
    Allocation { layers, ideal, next_step: next_step.unwrap_or(ideal).min(ideal) }
}

/// Smallest layer that still looks sharp at the given size.
pub fn layer_for_size(layers: &[Layer], width: u32, height: u32) -> usize {
    // A tile a little larger than the layer is fine; scaling up by 20% is hard to notice.
    let enough = |l: &Layer| {
        l.width as f32 * 1.2 >= width as f32 || l.height as f32 * 1.2 >= height as f32
    };
    layers.iter().position(enough).unwrap_or(layers.len().saturating_sub(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(priority: u8, max_layer: usize) -> Request {
        Request { priority, rates: vec![150_000, 500_000, 1_700_000], max_layer, current: None }
    }

    #[test]
    fn plenty_of_bandwidth_gives_everyone_their_best() {
        let a = allocate(10_000_000, &[req(0, 2), req(0, 1)]);
        assert_eq!(a.layers, [Some(2), Some(1)]);
        assert_eq!(a.ideal, 2_200_000);
        assert_eq!(a.next_step, a.ideal);
    }

    #[test]
    fn everyone_gets_something_before_anyone_gets_more() {
        let a = allocate(700_000, &[req(9, 2), req(0, 2), req(0, 2)]);
        assert_eq!(a.layers, [Some(0), Some(0), Some(0)]);
        let a = allocate(950_000, &[req(9, 2), req(0, 2), req(0, 2)]);
        assert_eq!(a.layers, [Some(1), Some(0), Some(0)]);
    }

    #[test]
    fn low_priority_is_paused_first() {
        let a = allocate(200_000, &[req(0, 2), req(5, 2)]);
        assert_eq!(a.layers, [None, Some(0)]);
        assert!(a.next_step > 150_000 && a.next_step < a.ideal);
    }

    #[test]
    fn holding_a_layer_needs_less_than_reaching_it() {
        let mut r = req(0, 1);
        assert_eq!(allocate(510_000, &[r.clone()]).layers, [Some(0)]);
        r.current = Some(1);
        assert_eq!(allocate(510_000, &[r]).layers, [Some(1)]);
    }

    #[test]
    fn empty_requests_are_harmless() {
        let none = Request { priority: 0, rates: vec![], max_layer: 0, current: None };
        assert_eq!(allocate(1_000, &[none]).layers, [None]);
        assert_eq!(allocate(1_000, &[]).ideal, 0);
    }

    #[test]
    fn picks_the_layer_for_a_tile() {
        let l = |w, h| Layer { rid: String::new(), width: w, height: h, max_bitrate: 0 };
        let layers = [l(320, 180), l(640, 360), l(1280, 720)];
        assert_eq!(layer_for_size(&layers, 200, 112), 0);
        assert_eq!(layer_for_size(&layers, 640, 360), 1);
        assert_eq!(layer_for_size(&layers, 1920, 1080), 2);
        assert_eq!(layer_for_size(&[], 100, 100), 0);
    }
}
