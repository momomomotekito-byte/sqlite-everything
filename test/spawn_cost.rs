use std::time::Instant;

fn main() {
    for threads in [2usize, 4] {
        let mut best = f64::INFINITY;
        for _ in 0..50 {
            let t0 = Instant::now();
            std::thread::scope(|scope| {
                for _ in 0..threads {
                    scope.spawn(|| std::hint::black_box(1u64 + 1));
                }
            });
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            if ms < best {
                best = ms;
            }
        }
        println!("{threads} threads spawn+join: {best:.3} ms (best of 50)");
    }
}
