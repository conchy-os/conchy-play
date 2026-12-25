# Сторонний код

Файлы и дорожки читают и декодируют модули [rpv](https://github.com/pedronalis/rpv)
(Copyright (c) 2026 Pedro Guina Saltareli, GPL-3.0-or-later) из форка
[conchy-os/rpv](https://github.com/conchy-os/rpv) с поддержкой видеокарт AMD, которые хранят
опорные кадры отдельно. Правила пропуска ненужных кадров в `src/engine/skip.rs` основаны на его коде.
