//! SHA-1 as Git uses it to name blobs. It identifies content here and protects
//! nothing, so its cryptographic weakness does not matter.

struct Sha1 {
    state: [u32; 5],
}

impl Sha1 {
    fn compress(&mut self, block: &[u8; 64]) {
        let mut words = [0_u32; 80];
        for (word, bytes) in words.iter_mut().zip(block.as_chunks().0) {
            *word = u32::from_be_bytes(*bytes);
        }
        for index in 16..80 {
            words[index] =
                (words[index - 3] ^ words[index - 8] ^ words[index - 14] ^ words[index - 16])
                    .rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = self.state;
        for (index, word) in words.iter().enumerate() {
            let (mix, constant) = match index {
                0..20 => ((b & c) | (!b & d), 0x5a82_7999),
                20..40 => (b ^ c ^ d, 0x6ed9_eba1),
                40..60 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc),
                _ => (b ^ c ^ d, 0xca62_c1d6),
            };
            let next = a
                .rotate_left(5)
                .wrapping_add(mix)
                .wrapping_add(e)
                .wrapping_add(constant)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = next;
        }
        for (state, value) in self.state.iter_mut().zip([a, b, c, d, e]) {
            *state = state.wrapping_add(value);
        }
    }
}

/// The object id `git hash-object` prints for these bytes in a SHA-1 repository.
pub(crate) fn blob_id(content: &[u8]) -> [u8; 20] {
    let mut message = format!("blob {}\0", content.len()).into_bytes();
    let header = message.len();
    let bits = (header as u64 + content.len() as u64) * 8;

    // The header shares the first block with the content; hash the rest in place.
    let (first, rest) = content.split_at(content.len().min(64 - header));
    message.extend_from_slice(first);
    let mut hash = Sha1 {
        state: [
            0x6745_2301,
            0xefcd_ab89,
            0x98ba_dcfe,
            0x1032_5476,
            0xc3d2_e1f0,
        ],
    };
    if let Ok(block) = message.as_slice().try_into() {
        hash.compress(block);
        let (blocks, remainder) = rest.as_chunks();
        for block in blocks {
            hash.compress(block);
        }
        message.clear();
        message.extend_from_slice(remainder);
    }
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bits.to_be_bytes());
    for block in message.as_chunks().0 {
        hash.compress(block);
    }

    let mut id = [0; 20];
    for (bytes, state) in id.as_chunks_mut().0.iter_mut().zip(hash.state) {
        *bytes = state.to_be_bytes();
    }
    id
}

#[cfg(test)]
mod tests {
    use std::{fs, process::Command};

    use super::*;

    #[test]
    fn matches_git_at_every_padding_boundary() {
        let directory = tempfile::tempdir().unwrap();
        let contents = (0..200)
            .chain([1000, 4096, 100_000])
            .map(|length| (0..length).map(|byte| (byte % 251) as u8).collect())
            .collect::<Vec<Vec<u8>>>();
        let mut command = Command::new("git");
        command.args(["hash-object", "--no-filters", "--"]);
        for (index, content) in contents.iter().enumerate() {
            let path = directory.path().join(index.to_string());
            fs::write(&path, content).unwrap();
            command.arg(path);
        }
        let output = command.output().unwrap();
        assert!(output.status.success());
        let expected = String::from_utf8(output.stdout).unwrap();
        let actual = contents
            .iter()
            .map(|content| {
                let hex = blob_id(content).map(|byte| format!("{byte:02x}"));
                hex.concat() + "\n"
            })
            .collect::<String>();
        assert_eq!(actual, expected);
    }
}
