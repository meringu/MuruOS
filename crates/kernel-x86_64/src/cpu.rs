//! GDT/TSS and an IDT that reports faults instead of triple-faulting silently.

use spin::Once;
use x86_64::instructions::segmentation::{Segment, CS};
use x86_64::instructions::tables::load_tss;
use x86_64::registers::control::Cr2;
use x86_64::structures::gdt::{Descriptor, GlobalDescriptorTable, SegmentSelector};
use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode};
use x86_64::structures::tss::TaskStateSegment;
use x86_64::VirtAddr;

const DOUBLE_FAULT_IST: u16 = 0;
static mut DF_STACK: [u8; 16 * 1024] = [0; 16 * 1024];

static TSS: Once<TaskStateSegment> = Once::new();
static GDT: Once<(GlobalDescriptorTable, SegmentSelector, SegmentSelector)> = Once::new();
static IDT: Once<InterruptDescriptorTable> = Once::new();

pub fn init() {
    let tss = TSS.call_once(|| {
        let mut t = TaskStateSegment::new();
        t.interrupt_stack_table[DOUBLE_FAULT_IST as usize] = VirtAddr::from_ptr(&raw const DF_STACK) + 16 * 1024u64;
        t
    });
    let (gdt, code, tss_sel) = GDT
        .call_once(|| {
            let mut g = GlobalDescriptorTable::new();
            let c = g.append(Descriptor::kernel_code_segment());
            let t = g.append(Descriptor::tss_segment(tss));
            (g, c, t)
        })
        .clone_parts();
    gdt.load();
    unsafe {
        CS::set_reg(code);
        load_tss(tss_sel);
    }
    IDT.call_once(|| {
        let mut idt = InterruptDescriptorTable::new();
        idt.breakpoint.set_handler_fn(breakpoint);
        idt.invalid_opcode.set_handler_fn(invalid_opcode);
        idt.general_protection_fault.set_handler_fn(gpf);
        idt.page_fault.set_handler_fn(page_fault);
        unsafe { idt.double_fault.set_handler_fn(double_fault).set_stack_index(DOUBLE_FAULT_IST) };
        idt
    })
    .load();
}

trait CloneParts {
    fn clone_parts(&'static self) -> (&'static GlobalDescriptorTable, SegmentSelector, SegmentSelector);
}
impl CloneParts for (GlobalDescriptorTable, SegmentSelector, SegmentSelector) {
    fn clone_parts(&'static self) -> (&'static GlobalDescriptorTable, SegmentSelector, SegmentSelector) {
        (&self.0, self.1, self.2)
    }
}

fn halt() -> ! {
    loop {
        x86_64::instructions::hlt();
    }
}

extern "x86-interrupt" fn breakpoint(f: InterruptStackFrame) {
    crate::println!("EXCEPTION: breakpoint\n{f:#?}");
}
extern "x86-interrupt" fn invalid_opcode(f: InterruptStackFrame) {
    crate::println!("EXCEPTION: invalid opcode\n{f:#?}");
    halt()
}
extern "x86-interrupt" fn gpf(f: InterruptStackFrame, code: u64) {
    crate::println!("EXCEPTION: general protection fault ({code})\n{f:#?}");
    halt()
}
extern "x86-interrupt" fn page_fault(f: InterruptStackFrame, code: PageFaultErrorCode) {
    crate::println!("EXCEPTION: page fault at {:?} ({code:?})\n{f:#?}", Cr2::read());
    halt()
}
extern "x86-interrupt" fn double_fault(f: InterruptStackFrame, _code: u64) -> ! {
    crate::println!("EXCEPTION: double fault\n{f:#?}");
    halt()
}
