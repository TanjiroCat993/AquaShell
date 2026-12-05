//! Пружины для анимаций. Смена цели посреди движения сохраняет позицию и скорость,
//! поэтому прерванное раскрытие не дёргается.

#[derive(Clone, Copy, Debug)]
pub struct Spring {
    pub value: f32,
    pub velocity: f32,
    pub target: f32,
    /// жёсткость (больше = быстрее)
    pub stiffness: f32,
    /// затухание (меньше = больше «пружинит»)
    pub damping: f32,
    /// точность остановки: для пикселей 0.05, для долей 0..1 около 0.002
    pub eps: f32,
}

impl Spring {
    /// Пружина в стиле Apple: response (с) и dampingFraction (0..1).
    pub fn apple(v: f32, response: f32, damping_fraction: f32) -> Self {
        let w = std::f32::consts::TAU / response.max(0.05);
        Spring { value: v, velocity: 0.0, target: v, stiffness: w * w, damping: 2.0 * damping_fraction * w, eps: 0.05 }
    }

    /// То же для величин 0..1 (прозрачность, «стеклянность»).
    pub fn unit(v: f32, response: f32, damping_fraction: f32) -> Self {
        let mut s = Spring::apple(v, response, damping_fraction);
        s.eps = 0.002;
        s
    }

    pub fn set(&mut self, t: f32) {
        self.target = t;
    }

    pub fn snap(&mut self, t: f32) {
        self.target = t;
        self.value = t;
        self.velocity = 0.0;
    }

    pub fn step(&mut self, dt: f32) {
        if self.settled() {
            self.value = self.target;
            self.velocity = 0.0;
            return;
        }
        // мелкие шаги полу-неявного Эйлера: устойчиво при любом dt до ~60 мс
        let n = ((dt / 0.004).ceil() as i32).clamp(1, 16);
        let h = dt / n as f32;
        for _ in 0..n {
            let force = -self.stiffness * (self.value - self.target) - self.damping * self.velocity;
            self.velocity += force * h;
            self.value += self.velocity * h;
        }
        if self.settled() {
            self.value = self.target;
            self.velocity = 0.0;
        }
    }

    pub fn settled(&self) -> bool {
        (self.value - self.target).abs() < self.eps && self.velocity.abs() < self.eps
    }
}

pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}
