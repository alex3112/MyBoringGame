// Targeted decompilation; the input executable is never modified or executed.
// All derived output goes outside the repo; only the Ghidra project is updated.
// @category VIctory.Analysis
import ghidra.app.script.GhidraScript;
import ghidra.app.cmd.disassemble.DisassembleCommand;
import ghidra.app.decompiler.DecompInterface;
import ghidra.app.decompiler.DecompileResults;
import ghidra.program.model.address.*;
import ghidra.program.model.listing.*;
import ghidra.program.model.symbol.SourceType;
import ghidra.program.model.data.*;
import java.nio.file.*;
import java.nio.charset.StandardCharsets;
import java.util.*;

public class DecompileMemory extends GhidraScript {
    private Address address(String hex) {
        return currentProgram.getImageBase().add(Long.parseUnsignedLong(hex,16));
    }
    @Override public void run() throws Exception {
        String[] args = getScriptArgs();
        if(args.length!=3) throw new IllegalArgumentException("targets.tsv output-dir repository-root");
        Path out=Paths.get(args[1]).toAbsolutePath().normalize();
        Path repo=Paths.get(args[2]).toRealPath();
        Files.createDirectories(out);
        out=out.toRealPath();
        if(out.startsWith(repo))
            throw new IllegalArgumentException("Derived output must stay outside repository");
        List<Function> functions=new ArrayList<>();
        for(String line:Files.readAllLines(Paths.get(args[0]))) {
            if(line.isBlank() || line.startsWith("#")) continue;
            String[] fields=line.split("\t");
            Address start=address(fields[0]), end=address(fields[1]).subtract(1);
            AddressSet body=new AddressSet(start,end);
            new DisassembleCommand(start,body,true).applyTo(currentProgram,monitor);
            Function f=currentProgram.getFunctionManager().getFunctionAt(start);
            if(f==null) f=currentProgram.getFunctionManager().createFunction(fields[2],start,body,SourceType.USER_DEFINED);
            else f.setName(fields[2],SourceType.USER_DEFINED);
            f.setBody(body);
            // Known XMem thunk ABI from the port; other functions remain inferred.
            DataType u64=UnsignedLongLongDataType.dataType, u32=UnsignedIntegerDataType.dataType;
            DataType ptr=new PointerDataType(VoidDataType.dataType,8);
            DataType p64=new PointerDataType(u64,8);
            DataType[] types=null; String[] names=null; DataType ret=ptr;
            if(fields[2].equals("XMemVirtualAlloc_thunk")) {
                types=new DataType[]{ptr,u64,u32,u64,u32};
                names=new String[]{"requested_base","bytes","kind","flags","protection"};
            } else if(fields[2].equals("XMemAllocatePhysicalPages_thunk")) {
                types=new DataType[]{u64,p64,p64}; names=new String[]{"flags","page_count_inout","page_numbers_out"};ret=IntegerDataType.dataType;
            } else if(fields[2].equals("XMemMapPhysicalPages_thunk")) {
                types=new DataType[]{ptr,u64,p64}; names=new String[]{"virtual_base","page_count","page_numbers"};
            }
            if(types!=null) {
                List<Parameter> params=new ArrayList<>();
                for(int i=0;i<types.length;i++) params.add(new ParameterImpl(names[i],types[i],currentProgram));
                f.updateFunction("__fastcall",new ReturnParameterImpl(ret,currentProgram),
                    Function.FunctionUpdateType.DYNAMIC_STORAGE_ALL_PARAMS,true,SourceType.USER_DEFINED,
                    params.toArray(new Parameter[0]));
            }
            functions.add(f);
        }
        DecompInterface decompiler=new DecompInterface();
        decompiler.openProgram(currentProgram);
        try {
            for(Function f:functions) {
                if(monitor.isCancelled()) break;
                DecompileResults result=decompiler.decompileFunction(f,90,monitor);
                String text="// RVA 0x"+Long.toHexString(f.getEntryPoint().subtract(currentProgram.getImageBase()))+"\n";
                text+=result.decompileCompleted()?result.getDecompiledFunction().getC():"// FAILED: "+result.getErrorMessage();
                String safeName=f.getName().replaceAll("[^A-Za-z0-9_.-]","_");
                Files.writeString(out.resolve(safeName+".c"),text,StandardCharsets.UTF_8);
                println(f.getName()+": "+(result.decompileCompleted()?"OK":result.getErrorMessage()));
            }
        } finally { decompiler.dispose(); }
    }
}
