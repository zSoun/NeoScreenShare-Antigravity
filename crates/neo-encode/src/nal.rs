/// Utilitários para inspecionar unidades NAL H.264 em formato Annex-B.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NalSlice<'a> {
    pub data: &'a [u8],
    pub nal_type: u8,
    pub nal_ref_idc: u8,
}

/// Divide um bitstream Annex-B (prefixos 00 00 01 ou 00 00 00 01) em slices de NAL sem o start code.
pub fn split_annex_b(bytes: &[u8]) -> Vec<NalSlice<'_>> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= bytes.len() {
        if i + 4 <= bytes.len()
            && bytes[i] == 0
            && bytes[i + 1] == 0
            && bytes[i + 2] == 0
            && bytes[i + 3] == 1
        {
            starts.push((i, i + 4));
            i += 4;
        } else if bytes[i] == 0 && bytes[i + 1] == 0 && bytes[i + 2] == 1 {
            starts.push((i, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }

    let mut out = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let payload_start = starts[idx].1;
        let payload_end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            bytes.len()
        };
        if payload_start < payload_end {
            let data = &bytes[payload_start..payload_end];
            let header = data[0];
            out.push(NalSlice {
                data,
                nal_type: header & 0x1F,
                nal_ref_idc: (header >> 5) & 0x03,
            });
        }
    }
    out
}

/// Verifica se o access unit Annex-B contém um quadro IDR (keyframe).
pub fn is_idr_access_unit(annex_b: &[u8]) -> bool {
    split_annex_b(annex_b).iter().any(|n| n.nal_type == 5)
}

/// Detecta camada temporal H.264 quando Temporal SVC está ativo:
/// Quadros de camada de aprimoramento (Layer 1) são não-referência (`nal_ref_idc == 0`, slice tipo 1).
pub fn infer_temporal_layer(annex_b: &[u8], svc_enabled: bool) -> u8 {
    if !svc_enabled {
        return 0;
    }
    let nals = split_annex_b(annex_b);
    let mut saw_vcl = false;
    let mut all_non_ref = true;
    for n in nals {
        if n.nal_type == 5 {
            return 0;
        }
        if n.nal_type == 1 {
            saw_vcl = true;
            if n.nal_ref_idc != 0 {
                all_non_ref = false;
            }
        }
    }
    if saw_vcl && all_non_ref {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_annex_b_idr_and_temporal_layers() {
        // SPS (0x67), PPS (0x68), IDR (0x65)
        let idr = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1f, 0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80, 0, 0, 1, 0x65,
            0x88, 0x84,
        ];
        let nals = split_annex_b(&idr);
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0].nal_type, 7);
        assert_eq!(nals[1].nal_type, 8);
        assert_eq!(nals[2].nal_type, 5);
        assert!(is_idr_access_unit(&idr));
        assert_eq!(infer_temporal_layer(&idr, true), 0);

        // Non-reference P-slice (nal_ref_idc = 0, nal_type = 1 => header = 0x01)
        let layer1 = [0, 0, 0, 1, 0x01, 0x9a, 0x10];
        assert!(!is_idr_access_unit(&layer1));
        assert_eq!(infer_temporal_layer(&layer1, true), 1);
        assert_eq!(infer_temporal_layer(&layer1, false), 0);

        // Reference P-slice (nal_ref_idc = 2, nal_type = 1 => header = 0x41)
        let layer0 = [0, 0, 0, 1, 0x41, 0x9a, 0x10];
        assert_eq!(infer_temporal_layer(&layer0, true), 0);
    }
}
