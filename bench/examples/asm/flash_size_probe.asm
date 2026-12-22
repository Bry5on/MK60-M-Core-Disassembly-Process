# flash_size_probe.asm - pure read-only probe (ZERO flash/MMIO writes, safe on bench or car).
#
# Purpose: classify readable flash size as 256 KB (0x000000..0x03FFFF), 384 KB (0x000000..0x05FFFF),
#          or 512 KB (0x000000..0x07FFFF), alongside CIR (0xEFFF06), Bank 0/1 EPEE (EFFA/EFFB),
#          and parity-shadow halfwords.
#
# Mechanism: reads guaranteed-mapped 256 KB words first, writes +0x14 = 0x00000100 (256 KB) and
#            COUNT = 24, then probes progressively higher boundaries. On smaller parts an unmapped
#            read takes a recoverable Access Error trap (OEM mfg session stays alive) and the host
#            reads back STATUS=0x55 plus the exact prefix + size verdict:
#              - 256 KB unit (e.g. 862.3):        traps at 0x0005FFFE -> COUNT=24, +0x14=0x00000100
#              - 384 KB unit (e.g. 818.3/820.3):  traps at 0x00060000 -> COUNT=32, +0x14=0x00000180
#              - 512 KB unit (e.g. 817.3/813.3):  returns cleanly     -> COUNT=48, +0x14=0x00000200
#
# Contract: see bench/examples/asm/CONTRACT.md (single-exec, r5=MBOX, zero args required).
#
# OUT DATA @MBOX+0x18 (BE 32-bit words, zero-extended, incremental COUNT):
#   +0x00 [COUNT= 4]  0x00EFFF06 raw halfword (CIR: 0xB7A6=256K, 0xA8A6=384K ROM, 0xA7A2=512K)
#   +0x04 [COUNT= 8]  0x00EFFA0A raw halfword (Bank 0 Main CMFRCTL: 0x0020=EPEE, 0x0000=locked)
#   +0x08 [COUNT=12]  0x00EFFB0A raw halfword (Bank 0 Parity CMFRCTL)
#   +0x0C [COUNT=16]  *(u16*)0x0003FFFE       (last halfword of 256 KB bank)
#   +0x10 [COUNT=20]  *(u16*)0x0013FFFE       (parity shadow of 0x0003FFFE: 1=erased, 0=even/ROM)
#   +0x14 [COUNT=24]  flash size verdict in KB: 0x0100 (256), 0x0180 (384), or 0x0200 (512)
#   --- 256 KB units trap cleanly here on 0x0005FFFE (STATUS=0x55, COUNT=24, verdict=256) ---
#   +0x18 [COUNT=28]  *(u16*)0x0005FFFE       (last halfword of 384 KB; updates +0x14 -> 384)
#   +0x1C [COUNT=32]  *(u16*)0x0015FFFE       (parity shadow of 0x0005FFFE)
#   --- 384 KB units trap cleanly here on 0x00060000 (STATUS=0x55, COUNT=32, verdict=384) ---
#   +0x20 [COUNT=36]  *(u16*)0x00060000       (start of 384..512 KB region)
#   +0x24 [COUNT=40]  *(u16*)0x0007FFFE       (last halfword of 512 KB; updates +0x14 -> 512)
#   +0x28 [COUNT=44]  0x00EFFA2A raw halfword (Bank 1 Main CMFRCTL; expect 0x0020 on 512 KB flash)
#   +0x2C [COUNT=48]  0x00EFFB2A raw halfword (Bank 1 Parity CMFRCTL; expect 0x0020 on 512 KB flash)

# ---- Save callee-saved r8..r15 (M-CORE ABI; preserves r0, r2, r8..r15) ----
subi   r0, 32
.hword 0x0078              # stm r8-r15, (r0)

# ---- Elevate via the mfcr-ss4 gate ----
movi   r14, 3
elevate:
mfcr   r1, ss4
mfcr   r1, psr
st.w   r1, (r5, 0x14)      # PSR -> MBOX+0x14 (top byte 0x80 => S=1)
btsti  r1, 0x1f
bt     elevated
subi   r14, 1
cmpnei r14, 0
bt     elevate
br     ret

elevated:
mov    r6, r5
addi   r6, 0x18            # r6 = DATA START (MBOX+0x18)
mov    r10, r5
addi   r10, 16             # r10 = MBOX+0x10 (STATUS/COUNT)
movi   r12, 0x55
st.b   r12, (r10, 0)       # STATUS = 0x55 (RAN)

# Build MMIO bases: r3 = 0x00EFFF00, r4 = 0x00EFFA00, r9 = 0x00EFFB00
bmaski r3, 16
lsli   r3, 8
bclri  r3, 20              # r3 = 0x00EFFF00
movi   r1, 5
lsli   r1, 8               # r1 = 0x00000500
mov    r4, r3
subu   r4, r1              # r4 = 0x00EFFA00
movi   r1, 1
lsli   r1, 8               # r1 = 0x00000100
mov    r9, r4
addu   r9, r1              # r9 = 0x00EFFB00
bgeni  r8, 20              # r8 = 0x00100000 (parity shadow offset)

# ---- Phase 1: guaranteed-mapped 256 KB baseline ----
# +0x00: EFFF06 (CIR)
ld.h   r1, (r3, 6)
st.w   r1, (r6, 0)
movi   r1, 4
st.b   r1, (r10, 1)        # COUNT = 4

# +0x04: EFFA0A (Bank 0 Main CMFRCTL)
ld.h   r1, (r4, 0x0A)
st.w   r1, (r6, 4)
movi   r1, 8
st.b   r1, (r10, 1)        # COUNT = 8

# +0x08: EFFB0A (Bank 0 Parity CMFRCTL)
ld.h   r1, (r9, 0x0A)
st.w   r1, (r6, 8)
movi   r1, 12
st.b   r1, (r10, 1)        # COUNT = 12

# +0x0C: *(u16*)0x0003FFFE (last halfword of 256 KB)
movi   r11, 4
lsli   r11, 16             # 0x00040000
subi   r11, 2              # 0x0003FFFE
ld.h   r1, (r11, 0)
st.w   r1, (r6, 12)
movi   r1, 16
st.b   r1, (r10, 1)        # COUNT = 16

# +0x10: *(u16*)0x0013FFFE (parity shadow of 0x0003FFFE)
addu   r11, r8             # 0x0013FFFE
ld.h   r1, (r11, 0)
st.w   r1, (r6, 16)
movi   r1, 20
st.b   r1, (r10, 1)        # COUNT = 20

# +0x14: baseline verdict = 256 KB (0x00000100) before probing above 256 KB
bgeni  r1, 8               # r1 = 256 (0x00000100)
st.w   r1, (r6, 20)
movi   r1, 24
st.b   r1, (r10, 1)        # COUNT = 24

# ---- Phase 2: probe 256..384 KB (traps cleanly on 256 KB units) ----
# +0x18: *(u16*)0x0005FFFE (last halfword of 384 KB)
movi   r7, 6
lsli   r7, 16              # r7 = 0x00060000 (kept for Phase 3)
mov    r11, r7
subi   r11, 2              # r11 = 0x0005FFFE
ld.h   r1, (r11, 0)        # *** 256 KB unit faults cleanly here (COUNT=24, +0x14=0x0100) ***
st.w   r1, (r6, 24)
movi   r1, 3
lsli   r1, 7               # r1 = 384 (0x00000180) -> upgrade +0x14 verdict to 384 KB
st.w   r1, (r6, 20)
movi   r1, 28
st.b   r1, (r10, 1)        # COUNT = 28

# +0x1C: *(u16*)0x0015FFFE (parity shadow of 0x0005FFFE)
addu   r11, r8             # 0x0015FFFE
ld.h   r1, (r11, 0)
st.w   r1, (r6, 28)
movi   r1, 32
st.b   r1, (r10, 1)        # COUNT = 32

# ---- Phase 3: probe 384..512 KB + Bank 1 CMFR islands (traps cleanly on 384 KB units) ----
# +0x20: *(u16*)0x00060000
ld.h   r1, (r7, 0)         # *** 384 KB unit faults cleanly here (COUNT=32, +0x14=0x0180) ***
st.w   r1, (r6, 32)
movi   r1, 36
st.b   r1, (r10, 1)        # COUNT = 36

# +0x24: *(u16*)0x0007FFFE (last halfword of 512 KB)
movi   r11, 8
lsli   r11, 16             # 0x00080000
subi   r11, 2              # 0x0007FFFE
ld.h   r1, (r11, 0)
st.w   r1, (r6, 36)
bgeni  r1, 9               # r1 = 512 (0x00000200) -> upgrade +0x14 verdict to 512 KB
st.w   r1, (r6, 20)
movi   r1, 40
st.b   r1, (r10, 1)        # COUNT = 40

# +0x28: EFFA2A (Bank 1 Main CMFRCTL)
addi   r4, 0x20            # r4 = 0x00EFFA20
ld.h   r1, (r4, 0x0A)
st.w   r1, (r6, 40)
movi   r1, 44
st.b   r1, (r10, 1)        # COUNT = 44

# +0x2C: EFFB2A (Bank 1 Parity CMFRCTL)
addi   r9, 0x20            # r9 = 0x00EFFB20
ld.h   r1, (r9, 0x0A)
st.w   r1, (r6, 44)
movi   r1, 48
st.b   r1, (r10, 1)        # COUNT = 48

# ---- Drop back to user mode, then return ----
drop:
mfcr   r1, psr
bclri  r1, 0x1f            # clear S (bit 31) -> USER
mtcr   r1, psr
ret:
.hword 0x0068              # ldm r8-r15, (r0)
addi   r0, 32
jmp    r15
