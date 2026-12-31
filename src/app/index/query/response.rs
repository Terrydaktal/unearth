use super::*;

pub(crate) fn begin_query_results(
    stream: UnixStream,
) -> Result<Option<BufReader<UnixStream>>, String> {
    let mut reader = BufReader::new(stream);
    let mut magic = [0u8; 8];
    if reader.read_exact(&mut magic).is_err() || &magic != QUERY_RESPONSE_MAGIC {
        return Ok(None);
    }
    let mut status = [0u8; 1];
    if reader.read_exact(&mut status).is_err() {
        return Ok(None);
    }
    if status[0] != 0 {
        return Err(read_query_string(&mut reader)?);
    }
    Ok(Some(reader))
}

pub(crate) fn read_query_results<F>(
    reader: &mut BufReader<UnixStream>,
    mut emit: F,
) -> Result<(), String>
where
    F: FnMut(SearchResult) -> Result<(), String>,
{
    read_query_results_with_readiness(reader, |result, _| emit(result))
}

/// Test only the bytes already buffered: filling the buffer here could itself
/// block and hide output from all preceding records behind a partial next frame.
fn next_query_frame_is_buffered(reader: &BufReader<UnixStream>) -> bool {
    let buffered = reader.buffer();
    let Some(length_bytes) = buffered.get(..4) else {
        return false;
    };
    let length = u32::from_le_bytes(length_bytes.try_into().expect("four-byte frame length"));
    buffered.len() - 4 >= length as usize
}

pub(super) fn read_query_results_with_readiness<F>(
    reader: &mut BufReader<UnixStream>,
    mut emit: F,
) -> Result<(), String>
where
    F: FnMut(SearchResult, bool) -> Result<(), String>,
{
    let mut frame = Vec::with_capacity(256);
    // Reuse the framing buffer across rows.
    loop {
        let mut length = [0u8; 4];
        reader.read_exact(&mut length).map_err(|e| e.to_string())?;
        let length = u32::from_le_bytes(length) as usize;
        if length == 0 {
            break;
        }
        if !(17..=QUERY_MAX_FRAME).contains(&length) {
            return Err("invalid fsxd query result frame".to_string());
        }
        frame.resize(length, 0);
        reader.read_exact(&mut frame).map_err(|e| e.to_string())?;
        let is_dir = frame[0] & 1 != 0;
        let is_symlink = frame[0] & 2 != 0;
        let activity = i64::from_le_bytes(
            frame[1..9]
                .try_into()
                .map_err(|_| "invalid activity field".to_string())?,
        );
        let size = i64::from_le_bytes(
            frame[9..17]
                .try_into()
                .map_err(|_| "invalid size field".to_string())?,
        );
        let path = String::from_utf8(frame[17..].to_vec()).map_err(|e| e.to_string())?;
        emit(
            SearchResult {
                path,
                path_encoded: true,
                is_dir,
                is_symlink,
                metadata: None,
                indexed_activity_nanos: (activity != i64::MIN).then_some(activity),
                indexed_size: (size >= 0 && size != i64::MIN).then_some(size as u64),
            },
            next_query_frame_is_buffered(reader),
        )?;
    }
    Ok(())
}
