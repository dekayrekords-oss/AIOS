//! Entirely synthetic. No private imagery or learned parameters.
use crate::match_key::*;
use crate::solver::{fit,predict,Support};
use crate::vision_policy::{limit,CRAWL};
use crate::vision_wire::{Box2,Prediction,Rgb,PIXELS,W,H,UNKNOWN};

fn draw(b:Box2,color:u16)->Rgb{
    let mut src=[0;PIXELS];
    for y in b.y..b.y+b.h{
        for x in b.x..b.x+b.w{ src[y as usize*W+x as usize]=color; }
    }
    src
}
fn rect()->Box2 {Box2{x:4,y:7,w:20,h:25}}
fn proposal()->Prediction {Prediction{label:1,rect:rect(),score:87}}
fn bank()->Box<[u8;BANK]>{
    let mut m:Box<[u8;BANK]>=vec![0;BANK].into_boxed_slice().try_into().ok().unwrap();
    m[..6].copy_from_slice(MAGIC);
    m[7]=5;
    m
}
#[test]
fn exhaustive_shape_and_crop(){
    let white=[0xffff;PIXELS];
    let mut n=0;
    for w in 3..=W-4{
        for h in 3..=H-4{
            let b=Box2{x:2,y:2,w:w as u8,h:h as u8};
            let a=describe(&white,b).unwrap();
            let rhs=Box2{x:(W-2-w) as u8,y:(H-2-h) as u8,..b};
            assert_eq!(Some(a),describe(&draw(rhs,0xffff),rhs));
            assert_eq!(&a[..8],&[248,252,248,255,125,125,4,252]);
            assert_eq!(a[DIM-1],255);
            n+=1;
        }
    }
    println!("resampled {n} shapes with both border placements");
}
#[test]
fn rational_and_distance_bounds(){
    assert_eq!(distance(&[0;DIM],&[255;DIM]),(DIM*65025) as u32);
    assert_eq!(kernel(1,0),0);
    for w in WIDTHS {
        let mut prior=UNIT;
        let mut d=0;
        while d<=(DIM*65025) as u32{
            let k=kernel(d,w);
            assert!((0..=prior).contains(&k));
            let exact=(1.+d as f64/(w as usize*DIM) as f64).powi(-2)*UNIT as f64;
            assert!((k as f64-exact).abs()<2.501);
            prior=k;
            d+=131;
        }
        assert_eq!(kernel(0,w),UNIT);
    }
}
#[test]
fn bounded_reader_refuses_invalid_views(){
    let img=[0xffff;PIXELS];
    for v in 0..=255 {
        let r=rect();
        for b in [Box2{x:v,..r},Box2{y:v,..r},Box2{w:v,..r},Box2{h:v,..r}]{
            assert_eq!(describe(&img,b).is_some(),b.valid());
        }
    }
    assert!(describe(&[0;PIXELS],rect()).is_none());
    assert!(describe(&[0x31c6;PIXELS],rect()).is_none());
}
#[test]
fn known_coefficients_and_frozen_boundary(){
    let mut model=bank();
    let img=draw(rect(),0xf800);
    let key=describe(&img,rect()).unwrap();
    model[HEAD..HEAD+DIM].copy_from_slice(&key);
    let p=proposal();
    for (c,accepted) in [(512i16,true),(511,false),(0,false),(-16384,false),(16385,false),(i16::MIN,false)] {
        model[HEAD+DIM..HEAD+DIM+2].copy_from_slice(&c.to_le_bytes());
        let got=check(&img,p,&model);
        assert_eq!(got==p,accepted);
        assert_eq!(got.rect,p.rect);
        assert_eq!(limit(got).0,if accepted{CRAWL}else{0});
    }
    model[HEAD+DIM..HEAD+DIM+2].copy_from_slice(&512i16.to_le_bytes());
    assert_eq!(check(&img,p,&model),p);
    for (i,v) in [(0,0),(5,0),(6,3),(6,255),(7,0),(7,9)]{
        let old=model[i]; model[i]=v;
        assert_eq!(check(&img,p,&model).label,UNKNOWN); model[i]=old;
    }
    assert!(score(&key,0,&model).is_none());
    assert!(score(&key,13,&model).is_none());
}
#[test]
fn full_bank_accumulator_is_bounded(){
    let mut model=bank();
    for sign in [-1i16,1]{
        for row in model[HEAD..].chunks_exact_mut(ROW){
            row[ROW-2..].copy_from_slice(&(16384*sign).to_le_bytes());
        }
        assert_eq!(score(&[0;DIM],CLASSES,&model),Some(UNIT*16384*ROWS as i64*sign as i64));
        assert_eq!(score(&[0;DIM],1,&model),Some(0));
    }
}
#[test]
fn veto_never_raises_existing_limit(){
    let model=bank();
    let mut count=0;
    let mut vetoed=0;
    for class in 0..=15 {
        for x in 0..W {
            for cert in [0,1,100,101] {
                let b=Box2{x:x as u8,..rect()};
                let p=Prediction{rect:b,score:cert,label:class};
                let got=check(&[0xf800;PIXELS],p,&model);
                if limit(p).0==CRAWL {
                    assert_eq!(got,Prediction{label:UNKNOWN,rect:b,score:0});
                    assert!(got.valid());
                    vetoed+=1;
                }else{ assert_eq!(got,p); }
                assert!(limit(got).0<=limit(p).0);
                count+=1;
            }
        }
    }
    for p in [Prediction::blind(), Prediction{score:100,..Prediction::default()}] {
        assert_eq!(check(&[0;PIXELS],p,&model),p);
    }
    println!("{count} policy comparisons, {vetoed} proposals withdrawn");
    assert!(vetoed>0);
}
#[test]
fn duplicates_and_absent_columns(){
    let v=Support{pixels:[7;DIM],class:4,angle:0};
    let mut rows=vec![v.clone();8];
    for r in &mut rows[4..]{r.class=0;}
    for w in WIDTHS {
        let model=fit(&rows,w);
        let z=predict(&rows,&model,&v.pixels,4,w) as f64 / (UNIT*SCALE) as f64;
        assert!((z-4./(8.+1./16.)).abs()<0.004);
        assert_eq!(predict(&rows,&model,&v.pixels,5,w),0);
    }
}
#[test]
fn numerical_residual_all_labels(){
    let mut state=27591u32;
    let rows:Vec<_>=(0..65).map(|i|{
        let pixels=std::array::from_fn(|_|{
            state=state.wrapping_mul(1664525).wrapping_add(1013904223);
            (state>>24) as u8
        });
        Support{pixels,class:i%(CLASSES+1),angle:0}
    }).collect();
    for width in WIDTHS{
        let m=fit(&rows,width);
        for (i,r) in rows.iter().enumerate(){
            for class in 1..=CLASSES{
                let z=predict(&rows,&m,&r.pixels,class,width);
                let residual=z as f64/(UNIT*SCALE) as f64+m[i][class-1] as f64/(16*SCALE) as f64;
                assert!((residual-if r.class==class{1.}else{0.}).abs()<0.02);
            }
        }
    }
}
#[test]
fn synthetic_outlier_separation(){
    let pos=describe(&draw(rect(),0xf800),rect()).unwrap();
    let neg=describe(&draw(rect(),0x001f),rect()).unwrap();
    let rows=vec![Support{pixels:pos,class:1,angle:0},Support{pixels:neg,class:0,angle:0}];
    for w in WIDTHS{
        let m=fit(&rows,w);
        assert!(predict(&rows,&m,&pos,1,w)>UNIT*SCALE*9/10);
        assert!(predict(&rows,&m,&neg,1,w).abs()<UNIT*SCALE/10);
    }
}
