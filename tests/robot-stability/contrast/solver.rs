//! Host-side fitting. Reduce a regularized kernel system by Cholesky
//! decomposition, then quantize the twelve output columns independently.
use crate::match_key::{distance,kernel,Key,CLASSES,SCALE,UNIT,ROWS,WIDTHS};
#[derive(Clone)]
pub struct Support {
    pub pixels:Key,
    pub class:usize,
    pub angle:usize,
}
pub type Coeff=[i16;CLASSES];

pub fn fit(rows:&[Support],w:u32)->Vec<Coeff> {
    let n=rows.len();
    assert!((1..=ROWS).contains(&n) && WIDTHS.contains(&w));
    assert!(rows.iter().all(|r| r.class<=CLASSES));
    let mut a=vec![0f64;n*n];
    let mut y=vec![[0f64;CLASSES];n];
    for i in 0..n {
        if rows[i].class>0 {y[i][rows[i].class-1]=1.;}
        for j in 0..=i{
            let mut entry=if i==j {1.+1./16.} else {
                kernel(distance(&rows[i].pixels,&rows[j].pixels),w) as f64/UNIT as f64
            };
            let (first,second)=(&a[i*n..i*n+j],&a[j*n..j*n+j]);
            for (&x,&y) in first.iter().zip(second) { entry-=x*y; }
            if i==j {
                assert!(entry.is_finite() && entry>0.0);
                a[i*n+i]=entry.sqrt();
                for z in &mut y[i]{*z/=a[i*n+i];}
            }else{
                a[i*n+j]=entry/a[j*n+j];
                for c in 0..CLASSES {y[i][c]-=a[i*n+j]*y[j][c];}
            }
        }
    }
    for i in (0..n).rev(){
        for j in i+1..n{
            for c in 0..CLASSES {y[i][c]-=a[j*n+i]*y[j][c];}
        }
        for z in &mut y[i]{*z/=a[i*n+i];}
    }
    y.into_iter().map(|v|v.map(|x|{
        let q=(x*SCALE as f64).round();
        assert!(q.is_finite() && q.abs()<=16384.);
        q as i16
    })).collect()
}
pub fn predict(rows:&[Support],alpha:&[Coeff],key:&Key,class:usize,w:u32)->i64{
    assert_eq!(rows.len(),alpha.len());
    assert!((1..=CLASSES).contains(&class) && WIDTHS.contains(&w));
    rows.iter().zip(alpha).map(|(r,a)|i64::from(a[class-1])*kernel(distance(key,&r.pixels),w)).sum()
}
