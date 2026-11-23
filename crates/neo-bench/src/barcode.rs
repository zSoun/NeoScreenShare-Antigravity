/// Código de barras visual robusto (16 bits de índice + 4 bits de checksum) desenhado no topo do quadro.
/// Cada bit ocupa um bloco 32×32 px em alto contraste (branco/preto), sobrevivendo facilmente à compressão H.264.
pub const CELL_SIZE: usize = 32;
pub const TOTAL_BITS: usize = 20;

fn checksum4(id: u16) -> u8 {
    let a = (id & 0xF) as u8;
    let b = ((id >> 4) & 0xF) as u8;
    let c = ((id >> 8) & 0xF) as u8;
    let d = ((id >> 12) & 0xF) as u8;
    (a ^ b ^ c ^ d ^ 0xA) & 0xF
}

/// Gera um quadro BGRA sintético (`width × height`) com o código de barras do `frame_id` no topo
/// e fundo dinâmico em movimento para exercitar estimação de movimento do encoder H.264.
pub fn synthesize_bgra_frame(width: u32, height: u32, frame_id: u16) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut bgra = vec![0u8; w * h * 4];

    // Fundo dinâmico animado (faixas diagonais suaves que se deslocam a cada quadro)
    let shift = (frame_id as usize) * 7;
    for y in CELL_SIZE..h {
        let row = &mut bgra[y * w * 4..(y + 1) * w * 4];
        for x in 0..w {
            let p = x * 4;
            let v = ((x + y + shift) & 0xFF) as u8;
            row[p] = v; // B
            row[p + 1] = ((y * 255) / h.max(1)) as u8; // G
            row[p + 2] = ((x * 255) / w.max(1)) as u8; // R
            row[p + 3] = 255; // A
        }
    }

    // Faixa superior escura atrás do código de barras
    for y in 0..CELL_SIZE.min(h) {
        let row = &mut bgra[y * w * 4..(y + 1) * w * 4];
        for x in 0..w {
            let p = x * 4;
            row[p] = 16;
            row[p + 1] = 16;
            row[p + 2] = 16;
            row[p + 3] = 255;
        }
    }

    let payload: u32 = ((frame_id as u32) << 4) | (checksum4(frame_id) as u32);
    for bit in 0..TOTAL_BITS {
        let is_one = ((payload >> (TOTAL_BITS - 1 - bit)) & 1) != 0;
        let val = if is_one { 240u8 } else { 16u8 };
        let x0 = bit * CELL_SIZE;
        let x1 = (x0 + CELL_SIZE).min(w);
        for y in 0..CELL_SIZE.min(h) {
            let row = &mut bgra[y * w * 4..(y + 1) * w * 4];
            for x in x0..x1 {
                let p = x * 4;
                row[p] = val;
                row[p + 1] = val;
                row[p + 2] = val;
                row[p + 3] = 255;
            }
        }
    }

    bgra
}

/// Lê o índice do quadro a partir do plano de luminância Y (`width × height`) decodificado.
pub fn decode_barcode_from_luma(luma: &[u8], width: u32, height: u32) -> Option<u16> {
    let w = width as usize;
    let h = height as usize;
    if luma.len() < w * h || w < TOTAL_BITS * CELL_SIZE || h < CELL_SIZE {
        return None;
    }

    let mut payload: u32 = 0;
    for bit in 0..TOTAL_BITS {
        let x0 = bit * CELL_SIZE + 8;
        let x1 = bit * CELL_SIZE + CELL_SIZE - 8;
        let y0 = 8;
        let y1 = CELL_SIZE - 8;

        let mut sum: u64 = 0;
        let mut count: u64 = 0;
        for y in y0..y1 {
            let row = &luma[y * w..(y + 1) * w];
            for &px in &row[x0..x1] {
                sum += px as u64;
                count += 1;
            }
        }
        let avg = (sum / count.max(1)) as u8;
        payload <<= 1;
        if avg >= 128 {
            payload |= 1;
        }
    }

    let id = (payload >> 4) as u16;
    let chk = (payload & 0xF) as u8;
    if checksum4(id) == chk {
        Some(id)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_encode::bgra_slice_to_nv12;

    #[test]
    fn barcode_roundtrips_through_nv12_conversion() {
        let w = 1280u32;
        let h = 720u32;
        for id in [0u16, 1, 42, 123, 999, 4095] {
            let bgra = synthesize_bgra_frame(w, h, id);
            let nv12 = bgra_slice_to_nv12(&bgra, w as usize, h as usize, (w * 4) as usize, w as usize, h as usize);
            let decoded = decode_barcode_from_luma(&nv12[..(w * h) as usize], w, h);
            assert_eq!(decoded, Some(id));
        }
    }
}
