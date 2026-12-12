ushr v0.8b, v1.8b, #3
shl v0.16b, v1.16b, #2
sshr v0.16b, v1.16b, #7
ushr v0.4s, v1.4s, #3
fmla v0.4s, v1.4s, v2.s[1]
fmul v0.4s, v1.4s, v2.s[0]
mul v0.4s, v1.4s, v2.s[1]
fmla v0.2d, v1.2d, v2.d[1]
movi v0.16b, #0x20
movi v0.2d, #0
