//! GDT/TSS and an IDT that reports faults instead of triple-faulting silently.

use spin::Once;
use x86_64::instructions::segmentation::{Segment, CS};
use x86_64::instructions::tables::load_tss;
use x86_64::registers::control::{Cr0, Cr0Flags, Cr2, Cr3, Cr4, Cr4Flags};
use x86_64::structures::gdt::{Descriptor, GlobalDescriptorTable, SegmentSelector};
use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode};
use x86_64::structures::paging::{PageTable, PageTableFlags};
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
        idt[crate::cores::WAKE].set_handler_fn(wake);
        unsafe { idt.double_fault.set_handler_fn(double_fault).set_stack_index(DOUBLE_FAULT_IST) };
        idt
    })
    .load();
}

/// The same tables for another core
pub fn init_other() {
    if let (Some((gdt, code, _)), Some(idt)) = (GDT.get(), IDT.get()) {
        gdt.load();
        unsafe { CS::set_reg(*code) };
        idt.load();
    }
}

/// Turns on the registers for floats. Only compiled programs use them.
pub fn start_floats() {
    unsafe {
        Cr0::update(|flags| {
            flags.remove(Cr0Flags::EMULATE_COPROCESSOR | Cr0Flags::TASK_SWITCHED);
            flags.insert(Cr0Flags::MONITOR_COPROCESSOR);
        });
        Cr4::update(|flags| flags.insert(Cr4Flags::OSFXSR | Cr4Flags::OSXMMEXCPT_ENABLE));
    }
}

/// Lets code run in a part of the memory. `offset` is where the bootloader has mapped the physical memory.
///
/// # Safety
/// The part has to belong to the kernel.
pub unsafe fn allow_code(offset: u64, start: u64, size: u64) {
    let mut at = start;
    while at < start + size {
        let mut table = Cr3::read().0.start_address().as_u64();
        // 512 GiB, 1 GiB, 2 MiB and 4 KiB for each entry
        for shift in [39, 30, 21, 12] {
            let entries = &mut *((offset + table) as *mut PageTable);
            let entry = &mut entries[(at >> shift) as usize & 511];
            entry.set_flags(entry.flags() - PageTableFlags::NO_EXECUTE);
            if shift == 12 || entry.flags().contains(PageTableFlags::HUGE_PAGE) {
                at = ((at >> shift) + 1) << shift;
                break;
            }
            table = entry.addr().as_u64();
        }
    }
    x86_64::instructions::tlb::flush_all();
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

extern "x86-interrupt" fn wake(_: InterruptStackFrame) {
    crate::cores::end_of_interrupt();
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
