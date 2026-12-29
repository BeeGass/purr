function slurm_cli_filter_setup_defaults(options, early)
    if not early then options.time = "15" end
    return slurm.SUCCESS
end

function slurm_cli_filter_pre_submit(options, offset)
    if options["job-name"] == "reserved" then
        slurm.log_user("Choose a different job name")
        return slurm.ERROR
    end
    if options.partition == "short" then options.time = "10" end
    return slurm.SUCCESS
end

function slurm_cli_filter_post_submit(offset, job_id, step_id)
    slurm.log_info("Accepted job %d", job_id)
end

return slurm.SUCCESS
