use rayon::prelude::*;

const ROWS_AT_ONCE: usize = 64;

pub fn multiply(left: &[f32], right: &[f32], inner: usize, out: &mut [f32]) {
    let columns = right.len() / inner;
    run(left, right, inner, columns, (columns as isize, 1), out);
}

fn run(left: &[f32], right: &[f32], inner: usize, columns: usize, (row_step, column_step): (isize, isize), out: &mut [f32]) {
    let rows = left.len() / inner;
    assert_eq!(left.len(), rows * inner);
    assert_eq!(right.len(), columns * inner);
    assert_eq!(out.len(), rows * columns);
    unsafe { matrixmultiply::sgemm(rows, inner, columns, 1.0, left.as_ptr(), inner as isize, 1, right.as_ptr(), row_step, column_step, 0.0, out.as_mut_ptr(), columns as isize, 1) }
}

pub fn softmax(values: &mut [f32]) {
    let top = values.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let mut total = 0.0;
    for value in values.iter_mut() {
        *value = (*value - top).exp();
        total += *value;
    }
    for value in values {
        *value /= total;
    }
}

pub fn gelu(value: f32) -> f32 {
    let x = value.abs() * std::f32::consts::FRAC_1_SQRT_2;
    let t = 1.0 / (1.0 + 0.3275911 * x);
    let tail = t * (0.2548296 + t * (-0.28449674 + t * (1.4214138 + t * (-1.453152 + t * 1.0614054)))) * (-x * x).exp();
    if value >= 0.0 { value * (1.0 - 0.5 * tail) } else { value * 0.5 * tail }
}

pub struct Linear {
    pub weight: Vec<f32>,
    pub bias: Vec<f32>,
    pub inputs: usize,
}

impl Linear {
    pub fn apply(&self, input: &[f32]) -> Vec<f32> {
        let outputs = self.weight.len() / self.inputs;
        let mut out = vec![0f32; input.len() / self.inputs * outputs];
        out.par_chunks_mut(ROWS_AT_ONCE * outputs).zip(input.par_chunks(ROWS_AT_ONCE * self.inputs)).for_each(|(out, input)| {
            run(input, &self.weight, self.inputs, outputs, (1, self.inputs as isize), out);
            if !self.bias.is_empty() {
                for row in out.chunks_exact_mut(outputs) {
                    for (value, bias) in row.iter_mut().zip(&self.bias) {
                        *value += bias;
                    }
                }
            }
        });
        out
    }
}

pub struct Norm {
    pub weight: Vec<f32>,
    pub bias: Vec<f32>,
}

impl Norm {
    pub fn apply(&self, input: &[f32]) -> Vec<f32> {
        let width = self.weight.len();
        let mut out = input.to_vec();
        out.par_chunks_mut(width).for_each(|row| {
            let mean = row.iter().sum::<f32>() / width as f32;
            let spread = row.iter().map(|value| (value - mean) * (value - mean)).sum::<f32>() / width as f32;
            let scale = 1.0 / (spread + 1e-5).sqrt();
            for ((value, weight), bias) in row.iter_mut().zip(&self.weight).zip(&self.bias) {
                *value = (*value - mean) * scale * weight + bias;
            }
        });
        out
    }
}

pub fn add(target: &mut [f32], other: &[f32]) {
    for (value, other) in target.iter_mut().zip(other) {
        *value += other;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matrices_multiply() {
        let mut out = [0f32; 4];
        multiply(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0], &[1.0, 2.0, 3.0, 4.0, 5.0, 6.0], 3, &mut out);
        assert_eq!(out, [22.0, 28.0, 49.0, 64.0]);
        let layer = Linear { weight: vec![1.0, 0.0, 2.0, 0.0, 1.0, 0.0], bias: vec![1.0, -1.0], inputs: 3 };
        assert_eq!(layer.apply(&[1.0, 2.0, 3.0]), [8.0, 1.0]);
    }

    #[test]
    fn gelu_matches_known_values() {
        for (input, wanted) in [(0.0, 0.0), (1.0, 0.8413447), (-1.0, -0.1586553), (3.0, 2.9959502), (-3.0, -0.0040498)] {
            assert!((gelu(input) - wanted).abs() < 1e-5, "{input}");
        }
    }

    #[test]
    fn softmax_adds_up_to_one() {
        let mut values = [1.0, 2.0, 1000.0];
        softmax(&mut values);
        assert!((values.iter().sum::<f32>() - 1.0).abs() < 1e-6 && values[2] > 0.99);
    }
}
