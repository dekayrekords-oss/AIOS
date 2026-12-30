/* Swatch. Never accepts a pathname and never obtains a file handle. */
#include "app_v1.h"
int swatch(const uint8_t *p,size_t n,uint8_t *out) {
    if (!out || !m_event(p,n)) return 0;
    uint8_t kind=M_WAIT;
    uint32_t rgb=0;
    if (p[2]==M_OPEN) {
        kind=M_FILL; rgb=0x142f43u;
    } else if (p[2]==M_KEY && !m_word(p+28)) {
        if (m_word(p+24)==32) kind=M_CHOOSE;
        if (m_word(p+24)==27) kind=M_EXIT;
    } else if (p[2]==M_SELECTED) {
        uint32_t h=17;
        for (size_t i=M_HEADER;i<n;i++) h=h*33u^p[i];
        kind=M_FILL; rgb=(h&0x007f7f7fu)|0x00404040u;
    }
    m_reply(p,out,kind,rgb);
    return 1;
}
