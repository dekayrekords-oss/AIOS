
// Verify publisher-visible response bytes, including uninstrumented callers.
fn raw_model<'a>(bytes: Vec<u8>, buf: &'a mut [u8]) -> Loaded<'a> {
    DISK.with(|d| *d.borrow_mut()=(bytes,0,false));
    let loaded = load_disk_model(buf).unwrap();
    DISK.with(|d| {
        let f=d.borrow();
        assert_eq!(f.1,MODEL_FILE_BYTES);
        assert!(!f.2);
    });
    loaded
}

fn set_output(bytes:&mut [u8], row:usize, col:usize, value:f32) {
    let gg=Gguf::parse(bytes).unwrap();
    let info=gg.tensor(b"output.weight").unwrap();
    assert_eq!(info.ne(1),4);
    assert!(col<info.ne(0) && row<4);
    let offset=gg.data_offset()+info.offset as usize+4*(row*info.ne(0)+col);
    bytes[offset..offset+4].copy_from_slice(&value.to_le_bytes());
}

#[test]
fn numeric_isolation() {
    use aios_bus::m2::{RESP_STATUS_ERROR as ERROR,RESP_STATUS_DONE as DONE};
    let mut buf=vec![0;MODEL_FILE_BYTES];
    let mut wrong=[0;5];
    let mut observed=[0;5];
    let mut totals=[0;5];
    let mut accepted=[0;5];
    let mut partial=0;
    let mut healthy=0;
    let mut wire=[0;LlmResponse::BYTES];
    let mut req=request();
    for width in [2usize,4,6,8] {
        for row in 0..4 {
            for (kind,value) in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, f32::MAX, -f32::MAX].into_iter().enumerate() {
                let mut bytes=file(width,128);
                if kind==4 {
                    // The finite first token is 2. Only a second forward sees
                    // an overflowing component on the previously zero column.
                    set_output(&mut bytes,2,3,2.0);
                    set_output(&mut bytes,row,2,value);
                } else {
                    set_output(&mut bytes,row,3,value);
                }
                let loaded=raw_model(bytes,&mut buf);
                for (zoned,metric) in [(false,false),(false,true),(true,true)] {
                    req.req_id+=1;
                    req.trace_id+=11;
                    req.seq_id+=2;
                    if kind==4 {
                        req.max_tokens=1;
                        let ok=generate(&loaded,&req,3,zoned,metric).unwrap();
                        assert_eq!((ok.0.status,ok.0.tokens_generated,ok.6),(DONE,1,0));
                        assert_eq!(ok.0.text(),b"<eos>");
                        req.max_tokens=2;
                    }
                    let (resp,_,_,_,_,_,bad,_)=generate(&loaded,&req,3,zoned,metric).unwrap();
                    resp.to_bytes(&mut wire).unwrap();
                    let rx=LlmResponse::from_bytes(&wire).unwrap();
                    assert_eq!((rx.req_id,rx.trace_id,rx.seq_id),(req.req_id,req.trace_id,req.seq_id));
                    totals[kind]+=1;
                    observed[kind]+=usize::from(bad>0);
                    accepted[kind]+=usize::from(rx.status==DONE);
                    partial+=usize::from(rx.tokens_generated!=0);
                    if bad!=1 || rx.status!=ERROR || rx.tokens_generated!=0 ||
                        rx.tok_per_sec_x100!=0 || rx.text()!=b"Invalid model output." ||
                        rx.chunk_token_count!=0 || rx.chunk_tokens!=[0,0] {
                        wrong[kind]+=1;
                    }
                }
                // Reload known-good bytes into the same fixed arena, then
                // confirm normal generation immediately follows a refusal.
                let normal=raw_model(file(width,128),&mut buf);
                req.req_id+=1;
                let ok=generate(&normal,&req,3,false,false).unwrap();
                assert_eq!((ok.0.status,ok.0.tokens_generated,ok.6),(DONE,2,0));
                assert_eq!(ok.0.text(),b"AA");
                healthy+=1;
            }
        }
    }
    println!("\nNUMERIC totals={totals:?} observed={observed:?} published_done={accepted:?} wrong={wrong:?} nonempty={partial} normal_after={healthy}");
    assert_eq!(totals,[48;5]);
    assert_eq!(observed,totals);
    assert_eq!((wrong,accepted,partial,healthy),([0;5],[0;5],0,80));
    println!("NUMERIC_PROVEN");
}
