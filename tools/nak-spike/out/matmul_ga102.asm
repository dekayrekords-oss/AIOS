block.u 0 L0 [] -> {
 ur0     = s2r sr[0x25]                                   // delay=1 wr:0
 ur1     = s2r sr[0x26]                                   // delay=1 wr:1
 r0      = s2r sr[0x21]                                   // delay=1 wr:2
 r1      = s2r sr[0x22]                                   // delay=1 wr:3
 r2      = mov ur0                                        // delay=4 wt=000001
 r0      = lea r2 4 r0                                    // delay=1 wt=000100
 r2      = mov ur1                                        // delay=4 wt=000010
 r1      = lea r2 4 r1                                    // delay=4 wt=001000
 r4      = shf.l.w.i32 r1 rZ 0x2                          // delay=1
 r2      = shf.l.w.i32 r0 rZ 0x8                          // delay=1
 r3      = prmt rZ [rZ] rZ                                // delay=1
 r5      = prmt rZ [rZ] rZ                                // delay=1
 r6      = lea r1 2 0x100                                 // delay=1
 r7      = prmt rZ [rZ] rZ                                // delay=2
 r8..12  = ld.global.a64.strong.gpu.b128 [r2..4+rZ], pT   // delay=2 rd:0 wr:1
 r2      = ld.global.a64.strong.gpu.b32 [r4..6+rZ], pT    // delay=1 wt=000001 rd:0 wr:2
 r3      = ld.global.a64.strong.gpu.b32 [r6..8+rZ], pT    // delay=1 rd:3 wr:4
 r4      = lea r1 2 0x200                                 // delay=1 wt=000001
 r5      = prmt rZ [rZ] rZ                                // delay=1
 r6      = lea r1 2 0x300                                 // delay=1 wt=001000
 r7      = prmt rZ [rZ] rZ                                // delay=3
 r4      = ld.global.a64.strong.gpu.b32 [r4..6+rZ], pT    // delay=2 rd:0 wr:3
 r5      = ld.global.a64.strong.gpu.b32 [r6..8+rZ], pT    // delay=2 wt=000001 rd:0 wr:5
 r6      = lea r0 8 0x10                                  // delay=1 wt=000001
 r7      = prmt rZ [rZ] rZ                                // delay=1
 r12     = lea r1 2 0x400                                 // delay=1
 r13     = prmt rZ [rZ] rZ                                // delay=3
 r16..20 = ld.global.a64.strong.gpu.b128 [r6..8+rZ], pT   // delay=2 wt=000010 rd:0 wr:1
 r6      = ld.global.a64.strong.gpu.b32 [r12..14+rZ], pT  // delay=2 wt=000101 rd:0 wr:2
 r12     = lea r1 2 0x500                                 // delay=1 wt=000001
 r13     = prmt rZ [rZ] rZ                                // delay=4
 r3      = fmul.ftz r9 r3                                 // delay=1 wt=010000
 r7      = ld.global.a64.strong.gpu.b32 [r12..14+rZ], pT  // delay=2 rd:0 wr:4
 r12     = lea r0 8 0x20                                  // delay=1 wt=000001
 r2      = ffma.ftz r8 r2 r3                              // delay=1
 r8      = lea r1 2 0x700                                 // delay=1
 r14     = lea r1 2 0x600                                 // delay=1
 r15     = prmt rZ [rZ] rZ                                // delay=1
 r9      = prmt rZ [rZ] rZ                                // delay=1
 r13     = prmt rZ [rZ] rZ                                // delay=2
 r2      = ffma.ftz r10 r4 r2                             // delay=1 wt=001000
 r3      = ld.global.a64.strong.gpu.b32 [r14..16+rZ], pT  // delay=1 rd:0 wr:3
 r4      = ld.global.a64.strong.gpu.b32 [r8..10+rZ], pT   // delay=1 wt=100010 rd:5 wr:1
 r20..24 = ld.global.a64.strong.gpu.b128 [r12..14+rZ], pT // delay=1 wt=010100 rd:2 wr:4
 r10     = lea r1 2 0x900                                 // delay=1
 r8      = lea r1 2 0x800                                 // delay=1 wt=100000
 r9      = prmt rZ [rZ] rZ                                // delay=1
 r2      = ffma.ftz r11 r5 r2                             // delay=1
 r11     = prmt rZ [rZ] rZ                                // delay=1
 r12     = lea r1 2 0xa00                                 // delay=1 wt=000100
 r13     = prmt rZ [rZ] rZ                                // delay=1
 r5      = ld.global.a64.strong.gpu.b32 [r8..10+rZ], pT   // delay=2 rd:2 wr:5
 r9      = ld.global.a64.strong.gpu.b32 [r10..12+rZ], pT  // delay=1 wt=000101 rd:2 wr:0
 r14     = lea r1 2 0xb00                                 // delay=1
 r15     = prmt rZ [rZ] rZ                                // delay=1
 r10     = ld.global.a64.strong.gpu.b32 [r12..14+rZ], pT  // delay=1 wt=001100 rd:2 wr:3
 r11     = prmt rZ [rZ] rZ                                // delay=1
 r2      = ffma.ftz r16 r6 r2                             // delay=1
 r8      = lea r0 8 0x30                                  // delay=1
 r6      = ld.global.a64.strong.gpu.b32 [r14..16+rZ], pT  // delay=2 wt=010010 rd:1 wr:4
 r15     = mov r11                                        // delay=1 wt=000010
 r14     = mov r8                                         // delay=5
 r24..28 = ld.global.a64.strong.gpu.b128 [r14..16+rZ], pT // delay=2 wt=100000 rd:1 wr:5
 r14     = lea r1 2 0xd00                                 // delay=1 wt=000010
 r12     = lea r1 2 0xc00                                 // delay=1 wt=000100
 r13     = prmt rZ [rZ] rZ                                // delay=1
 r15     = prmt rZ [rZ] rZ                                // delay=3
 r2      = ffma.ftz r17 r7 r2                             // delay=1
 r8      = ld.global.a64.strong.gpu.b32 [r12..14+rZ], pT  // delay=1 rd:1 wr:2
 r7      = ld.global.a64.strong.gpu.b32 [r14..16+rZ], pT  // delay=1 wt=001001 rd:0 wr:3
 r12     = lea r1 2 0xe00                                 // delay=1 wt=000010
 r13     = prmt rZ [rZ] rZ                                // delay=1
 r14     = lea r1 2 0xf00                                 // delay=1 wt=000001
 r2      = ffma.ftz r18 r3 r2                             // delay=2
 r15     = prmt rZ [rZ] rZ                                // delay=1
 r3      = ld.global.a64.strong.gpu.b32 [r12..14+rZ], pT  // delay=1 wr:0
 r2      = ffma.ftz r19 r4 r2                             // delay=3
 r4      = ld.global.a64.strong.gpu.b32 [r14..16+rZ], pT  // delay=1 wr:1
 r2      = ffma.ftz r20 r5 r2                             // delay=4
 r2      = ffma.ftz r21 r9 r2                             // delay=4
 r2      = ffma.ftz r22 r10 r2                            // delay=4
 r2      = ffma.ftz r23 r6 r2                             // delay=4 wt=010000
 r2      = ffma.ftz r24 r8 r2                             // delay=4 wt=100100
 r2      = ffma.ftz r25 r7 r2                             // delay=4 wt=001000
 r2      = ffma.ftz r26 r3 r2                             // delay=1 wt=000001
 r0      = lea r0 6 r1                                    // delay=3
 r1      = ffma.ftz r27 r4 r2                             // delay=1 wt=000010
 r2      = shf.l.w.i32 r0 rZ 0x2                          // delay=1
 r3      = prmt rZ [rZ] rZ                                // delay=5
           st.global.a64.strong.gpu.b32 [r2..4+rZ] r1     // delay=2 rd:0
           exit                                           // delay=1 wt=000001
} -> []
