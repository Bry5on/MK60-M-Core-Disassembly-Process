# sweep.asm - self-advancing strided memory scanner (`mfg-loop --data sweep` / GUI Loop).
#
# Purpose: read up to 127 samples per pass from cursor (arg0) through END (arg1, inclusive) at
#          byte stride arg2, storing each sample as a big-endian halfword in DATA so the host
#          can log `addr = value` and automatically skip unmapped Access Error traps via PASS.
#
# Contract: see bench/examples/asm/CONTRACT.md.
#
# IN   arg0   @MBOX+0x00  word   cursor = next address to sample (routine advances it in place)
#      arg1   @MBOX+0x04  word   END = last address to sample, INCLUSIVE
#      arg2   @MBOX+0x08  word   STEP = byte stride between samples (e.g. 0x2 for halfwords)
#      arg3   @MBOX+0x0C  word   PACKED {width<<8 | gate}:
#                                  gate  = bit 0: 0 = plain read; 1 = bracket read with SS0<<1
#                                  width = (arg3>>8): 0/2 = halfword (default), 1 = byte, 4 = word
# I/O  PASS   @MBOX+0x13  byte   1 in = SKIP dead addr in arg0 (+STEP); 0x55 out = window completed
# OUT  arg0   @MBOX+0x00  word   on fault = dead address; else next cursor
#      STATUS @MBOX+0x10  byte   0x55 = ran this pass
#      COUNT  @MBOX+0x11  byte   2 * samples written this pass (0..254), updated per sample
#      DONE   @MBOX+0x12  byte   0 = more passes; 1 = cursor passed END
#      PSR    @MBOX+0x14  word   elevation PSR (top byte 0x80 => S=1)
#      DATA   @MBOX+0x18  COUNT  big-endian halfwords (sample i = cursor0 + i*STEP)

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

# ---- Load args and set up mailbox pointers ----
elevated:
ld.w   r3, (r5, 0)        # arg0 (cursor)
ld.w   r4, (r5, 4)        # arg1 (END, inclusive)
mov    r6, r5
addi   r6, 0x18           # r6 = DATA START (MBOX+0x18)
mov    r10, r5
addi   r10, 16            # r10 = MBOX+0x10 (STATUS/COUNT/DONE/PASS)
movi   r12, 0x55
st.b   r12, (r10, 0)      # STATUS = 0x55 (RAN)

ld.w   r13, (r5, 8)       # arg2 = STEP (byte stride)
ld.w   r14, (r5, 12)      # arg3 = packed {width<<8 | gate}
mov    r11, r14
lsri   r11, 8             # r11 = width (0/2 = halfword, 1 = byte, 4 = word)

# ---- PASS-byte fault handling: honor SKIP=1, then clear PASS to 0 ----
ld.b   r7, (r10, 3)       # read host SKIP request (MBOX+0x13)
movi   r1, 0
st.b   r1, (r10, 3)       # clear PASS: a trap from here leaves PASS=0
cmpnei r7, 0
bf     noskip
addu   r3, r13            # SKIP: cursor += STEP
noskip:
mov    r8, r6             # dst walker = START
movi   r12, 0             # byte count = 2 * samples
movi   r9, 0x7f           # cap = 127 samples/pass (127 * 2 = 254 <= 255)
sloop:
cmphs  r4, r3             # C = (END >= cursor)
bf     range_done
cmpnei r9, 0
bf     wdone
st.w   r3, (r5, 0)        # persist cursor before read (trap leaves arg0 = dead addr)
btsti  r14, 0             # gate = arg3 bit 0 (SS0 window)?
bf     read
mfcr   r1, ss0
lsli   r1, 1
mtcr   r1, ss0
read:
cmpnei r11, 1             # width == 1 (byte)?
bf     rd_b
cmpnei r11, 4             # width == 4 (word)?
bf     rd_w
ld.h   r7, (r3, 0)        # halfword read (default) *** faults abort here ***
br     rd_done
rd_b:
ld.b   r7, (r3, 0)        # byte read (zero-extended -> 0x00XX)
br     rd_done
rd_w:
ld.w   r7, (r3, 0)        # word read (st.h stores low 16 bits)
rd_done:
btsti  r14, 0
bf     store
mfcr   r1, ss0
lsri   r1, 1
mtcr   r1, ss0
store:
st.h   r7, (r8, 0)
addu   r3, r13            # cursor += STEP
addi   r8, 2
addi   r12, 2
st.b   r12, (r10, 1)      # incremental COUNT keeps good prefix on fault
subi   r9, 1
br     sloop
range_done:
movi   r1, 1
st.b   r1, (r10, 2)       # DONE = 1 (MBOX+0x12)
wdone:
st.w   r3, (r5, 0)        # persist next cursor
st.b   r12, (r10, 1)      # final COUNT
movi   r1, 0x55
st.b   r1, (r10, 3)       # PASS = 0x55 (window completed normally)

# ---- Drop back to user mode, then return ----
drop:
mfcr   r1, psr
bclri  r1, 0x1f
mtcr   r1, psr
ret:
.hword 0x0068             # ldm r8-r15, (r0)
addi   r0, 32
jmp    r15
