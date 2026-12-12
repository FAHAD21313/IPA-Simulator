ldr x0, #64
ldr w1, #64
ldrsw x2, #64
ldr d3, #64
ldr q4, #64
prfm pldl1keep, [x0]
prfm pldl1keep, #64
fcsel s0, s1, s2, eq
fcsel d0, d1, d2, eq
umulh x0, x1, x2
ldar w0, [x1]
ldar x0, [x1]
stlr x0, [x1]
ldapr x0, [x1]
ldaxr x0, [x1]
ldpsw x0, x1, [x2]
ldnp x0, x1, [x2]
stnp q0, q1, [x2]
fccmp d0, d1, #0, eq
fccmpe d0, d1, #0, eq
fcvtzs w0, d0, #4
scvtf d0, w0, #4
fmov d0, #1.0
frintx d0, d1
frinta d0, d1
fcvt h0, s1
fcvt s0, h1
fcvtas x0, d0
ld1 {v0.16b}, [x0]
ld1 {v0.16b, v1.16b}, [x0], #32
st1 {v0.4s}, [x0]
ld1r {v0.4s}, [x0]
ld2 {v0.4s, v1.4s}, [x0]
tbl v0.16b, {v0.16b}, v1.16b
cnt v0.8b, v0.8b
addv b0, v0.8b
uaddlv h0, v0.8b
ext v0.16b, v1.16b, v2.16b, #3
casal x0, x1, [x2]
ldadd w0, w1, [x2]
ldaddal x0, x1, [x2]
swpal x0, x1, [x2]
ldclral w0, w1, [x2]
ldsetal w0, w1, [x2]
crc32cx w0, w1, x2
rbit x0, x1
pacibsp
autibsp
retab
braa x0, x1
blraa x0, x1
xpaclri
paciasp
ldraa x0, [x1]
dmb ish
dsb sy
isb
mrs x0, tpidrro_el0
mrs x0, fpcr
mrs x0, nzcv
mrs x0, cntvct_el0
mrs x0, dczid_el0
dc zva, x0
dc civac, x0
ic ivau, x0
yield
wfe
sev
brk #1
svc #0x80
nop
