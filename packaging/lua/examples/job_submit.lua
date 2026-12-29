-- The site accepts short experiments, labelled with the submitting user's ID.
function slurm_job_submit(job, partitions, uid)
    if job.time_limit == slurm.NO_VAL or job.time_limit > 60 then
        slurm.log_user("Choose a limit of at most 60 minutes")
        return slurm.ERROR
    end
    job.comment = "checked for " .. uid
    if job.environment then job.environment.SITE_LIMIT = tostring(job.time_limit) end
    slurm.log_info("Checked %s", job.name)
    return slurm.SUCCESS
end

function slurm_job_modify(changes, current, partitions, uid)
    if changes.time_limit ~= slurm.NO_VAL and changes.time_limit > 60 then
        slurm.user_msg("Job %d cannot exceed 60 minutes", current.job_id)
        return slurm.FAILURE
    end
    changes.comment = "updated by " .. uid
    return slurm.SUCCESS
end

return slurm.SUCCESS
