# flash_discriminators.asm - pure read-only probe (ZERO writes, safe on bench or car).
#
# Purpose: read the two hardware flashability / silicon-variant discriminators:
#   (1) bit 5 (EPEE) of Bank 0 CMFRCTL at 0x00EFFA0A (main) and 0x00EFFB0A (parity);
#   (2) Chip ID Register (CIR) at 0x00EFFF06 and bit 2 of its high byte (the reset handler's gate).
#
# Known values across verified E46/R50 MK60 modules:
#   512 KB flash (817.3 / 813.3): EFFA0A/EFFB0A = 0x0020 (EPEE=1), EFFF06 = 0xA7A2 (hi 0xA7, bit2=1)
#   256 KB flash (862.3):         EFFA0A/EFFB0A = 0x0020 (EPEE=1), EFFF06 = 0xB7A6 (hi 0xB7, bit2=1)
#   384 KB ROM/OTP (818.3/820.3): EFFA0A/EFFB0A = 0x0000 (EPEE=0), EFFF06 = 0xA8A6 (hi 0xA8, bit2=0)
#
# Contract: see bench/examples/asm/CONTRACT.md (single-exec, r5=MBOX, zero args required).
#
# OUT DATA @MBOX+0x18 (6 big-endian 32-bit words, COUNT = 24):
#   +0x00  0x00EFFA0A raw halfword (Bank 0 Main CMFRCTL)
#   +0x04  0x00EFFB0A raw halfword (Bank 0 Parity CMFRCTL)
#   +0x08  EFFA0A bit 5 (EPEE) flag (0 or 1)
#   +0x0C  EFFB0A bit 5 (EPEE) flag (0 or 1)
#   +0x10  0x00EFFF06 raw halfword (CIR)
#   +0x14  0x00EFFF06 high-byte bit 2 flag (0 or 1)

# ---- Save callee-saved r8..r15 (M-CORE ABI; preserves r0, r2, r8..r15) ----
subi   r0, 32
.hword 0x0078             # stm r8-r15, (r0)

# ---- Elevate via the mfcr-ss4 gate ----
movi   r14, 3
elevate:
mfcr   r1, ss4
mfcr   r1, psr
st.w   r1, (r5, 0x14)     # PSR -> MBOX+0x14 (top byte 0x80 => S=1)
btsti  r1, 0x1f
bt     elevated
subi   r14, 1
cmpnei r14, 0
bt     elevate
br     ret

elevated:
mov    r6, r5
addi   r6, 0x18           # r6 = DATA START (MBOX+0x18)
mov    r10, r5
addi   r10, 16            # r10 = MBOX+0x10 (STATUS/COUNT)
movi   r12, 0x55
st.b   r12, (r10, 0)      # STATUS = 0x55 (RAN)

# Build MMIO bases: r3 = 0x00EFFF00, r4 = 0x00EFFA00, r9 = 0x00EFFB00
bmaski r3, 16
lsli   r3, 8
bclri  r3, 20             # r3 = 0x00EFFF00
movi   r1, 5
lsli   r1, 8              # r1 = 0x00000500
mov    r4, r3
subu   r4, r1             # r4 = 0x00EFFA00
movi   r1, 1
lsli   r1, 8              # r1 = 0x00000100
mov    r9, r4
addu   r9, r1             # r9 = 0x00EFFB00

# --- EFFA0A (Bank 0 Main CMFRCTL) ---
ld.h   r1, (r4, 0x0A)
st.w   r1, (r6, 0)        # +0x00: raw halfword
movi   r7, 0
btsti  r1, 5              # C = bit 5 (EPEE)
bf     a_done
movi   r7, 1
a_done:
st.w   r7, (r6, 8)        # +0x08: EFFA0A EPEE flag

# --- EFFB0A (Bank 0 Parity CMFRCTL) ---
ld.h   r1, (r9, 0x0A)
st.w   r1, (r6, 4)        # +0x04: raw halfword
movi   r7, 0
btsti  r1, 5              # C = bit 5 (EPEE)
bf     b_done
movi   r7, 1
b_done:
st.w   r7, (r6, 12)       # +0x0C: EFFB0A EPEE flag

# --- EFFF06 (CIR; mirror the reset handler: byte @0xEFFF06, btsti bit 2) ---
ld.h   r1, (r3, 6)
st.w   r1, (r6, 16)       # +0x10: CIR raw halfword
ld.b   r1, (r3, 6)        # high byte @0xEFFF06 (0xA7 / 0xB7 / 0xA8)
movi   r7, 0
btsti  r1, 2              # C = bit 2 of high byte
bf     f_done
movi   r7, 1
f_done:
st.w   r7, (r6, 20)       # +0x14: CIR high-byte bit 2 flag

movi   r1, 24
st.b   r1, (r10, 1)       # COUNT = 24

# ---- Drop back to user mode, then return ----
drop:
mfcr   r1, psr
bclri  r1, 0x1f
mtcr   r1, psr
ret:
.hword 0x0068             # ldm r8-r15, (r0)
addi   r0, 32
jmp    r15
