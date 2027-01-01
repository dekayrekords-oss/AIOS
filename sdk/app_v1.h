#ifndef MEOW_APP_V1_H
#define MEOW_APP_V1_H
#include <stdint.h>
#include <stddef.h>
enum meow_v1 {
    M_HEADER=32,M_LIMIT=3584,M_OPEN=1,M_KEY=2,M_POINT=3,M_SELECTED=4,
    M_CANCEL=5,M_LOST=6,M_FILL=16,M_CHOOSE=17,M_WAIT=18,M_EXIT=19
};
static inline uint32_t m_word(const uint8_t *p) {
    return (uint32_t)p[0]|((uint32_t)p[1]<<8)|((uint32_t)p[2]<<16)|((uint32_t)p[3]<<24);
}
static inline int m_event(const uint8_t *p,size_t n) {
    if (!p || n<M_HEADER || n>M_HEADER+M_LIMIT || m_word(p+4)!=n) return 0;
    if (p[0]!=1 || p[1] || p[3] || !(m_word(p+8)|m_word(p+12))
            || !(m_word(p+16)|m_word(p+20))) return 0;
    if (p[2]!=M_SELECTED && n!=M_HEADER) return 0;
    const uint32_t a=m_word(p+24), b=m_word(p+28);
    switch (p[2]) {
        case M_OPEN: return a && b;
        case M_KEY: return a<=65535 && b<=255;
        case M_POINT: return b<=255;
        case M_SELECTED: case M_CANCEL: case M_LOST: return !a && !b;
        default: return 0;
    }
}
/* Caller supplies disjoint, writable 32-byte output and valid input span. */
static inline void m_reply(const uint8_t *p,uint8_t *out,uint8_t kind,uint32_t a) {
    for (size_t i=0;i<M_HEADER;i++) out[i]=0;
    out[0]=1;out[2]=kind;out[4]=M_HEADER;
    for (size_t i=8;i<24;i++) out[i]=p[i];
    for (size_t i=0;i<4;i++) out[24+i]=(uint8_t)(a>>(8*i));
}
#ifdef __cplusplus
extern "C" {
#endif
int swatch(const uint8_t *,size_t,uint8_t *);
#ifdef __cplusplus
}
#endif
#endif
